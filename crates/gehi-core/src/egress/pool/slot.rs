use super::super::EgressConfig;
use super::super::aimd::{AimdConfig, AimdController};
use super::super::redact::{redact_proxy_url, sanitize_error_text};
use crate::error::{GehiError, Result};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{debug, warn};
use wreq::{Client, Proxy};
use wreq_util::Emulation;

pub(super) const MAX_ACTIVE_HEDGES: usize = 16;

pub(super) struct EgressSlot {
    pub(super) config: EgressConfig,
    timeout: Duration,
    disable_system_proxy: bool,
    pub(super) clients: Vec<RwLock<Client>>,
    /// Per-client generation counter (even = steady state, odd = rebuild in progress).
    /// Prevents N-way rebuild stampedes when many H2 streams hit GOAWAY/reset simultaneously.
    client_gens: Vec<AtomicU64>,
    next_client: AtomicUsize,
    pub(super) aimd: Mutex<AimdController>,
}

impl EgressSlot {
    pub(super) fn new(
        config: EgressConfig,
        timeout: Duration,
        disable_system_proxy: bool,
        aimd_overrides: Option<AimdConfig>,
    ) -> Result<Self> {
        let k = config.connections.clamp(1, 16);
        let mut clients = Vec::with_capacity(k);
        let mut client_gens = Vec::with_capacity(k);
        for _ in 0..k {
            let client = build_wreq_client(&config, timeout, disable_system_proxy)?;
            clients.push(RwLock::new(client));
            client_gens.push(AtomicU64::new(0));
        }

        let mut aimd_cfg = aimd_overrides.unwrap_or_default();
        aimd_cfg.min_concurrency = config.min_concurrency.max(1);
        aimd_cfg.initial_concurrency = config.initial_concurrency;
        aimd_cfg.max_concurrency = config.max_concurrency;
        aimd_cfg.max_rps = config.max_rps;

        let aimd = AimdController::new(config.name.clone(), aimd_cfg);

        Ok(Self {
            config,
            timeout,
            disable_system_proxy,
            clients,
            client_gens,
            next_client: AtomicUsize::new(0),
            aimd: Mutex::new(aimd),
        })
    }

    pub(super) fn pick_client(&self) -> (usize, u64, Client) {
        let idx = self.next_client.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        let guard = self.clients[idx]
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = self.client_gens[idx].load(Ordering::Acquire);
        (idx, generation, guard.clone())
    }

    pub(super) fn rebuild_client(&self, idx: usize, observed_gen: u64) -> bool {
        // Odd generation means a rebuild is already in flight; skip redundant work.
        if observed_gen & 1 == 1 {
            return false;
        }
        // Only the single task that transitions `2k -> 2k + 1` performs the rebuild.
        let in_flight_gen = observed_gen.wrapping_add(1);
        if self.client_gens[idx]
            .compare_exchange(
                observed_gen,
                in_flight_gen,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }

        let next_steady_gen = observed_gen.wrapping_add(2);
        match build_wreq_client(&self.config, self.timeout, self.disable_system_proxy) {
            Ok(fresh) => {
                let mut guard = self.clients[idx]
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *guard = fresh;
                self.client_gens[idx].store(next_steady_gen, Ordering::Release);
                drop(guard);
                debug!(
                    egress = %self.config.name,
                    client_idx = idx,
                    generation = next_steady_gen,
                    "rebuilt persistent wreq client after fatal transport error"
                );
                true
            }
            Err(err) => {
                self.client_gens[idx].store(next_steady_gen, Ordering::Release);
                let safe_err =
                    sanitize_error_text(&err.to_string(), self.config.proxy_url.as_deref());
                warn!(
                    egress = %self.config.name,
                    client_idx = idx,
                    error = %safe_err,
                    "failed to rebuild wreq client"
                );
                false
            }
        }
    }
}

fn build_wreq_client(
    config: &EgressConfig,
    timeout: Duration,
    disable_system_proxy: bool,
) -> Result<Client> {
    let connect_timeout = timeout.min(Duration::from_secs(15));
    let mut builder = Client::builder()
        .emulation(Emulation::Chrome147)
        .redirect(wreq::redirect::Policy::none())
        .timeout(timeout)
        .connect_timeout(connect_timeout);

    if let Some(ref proxy_url) = config.proxy_url {
        let proxy = Proxy::all(proxy_url).map_err(|e| {
            let safe_url = redact_proxy_url(proxy_url);
            let safe_err = sanitize_error_text(&e.to_string(), Some(proxy_url));
            GehiError::invalid_input(format!(
                "invalid proxy URL '{}' for egress '{}': {safe_err}",
                safe_url, config.name
            ))
        })?;
        builder = builder.proxy(proxy);
    } else if disable_system_proxy {
        builder = builder.no_proxy();
    }

    builder.build().map_err(|e| {
        let safe_err = sanitize_error_text(&e.to_string(), config.proxy_url.as_deref());
        GehiError::network(format!(
            "failed to build HTTP client for egress '{}': {safe_err}",
            config.name
        ))
    })
}

pub(super) struct SlotPermitGuard {
    slot: Arc<EgressSlot>,
    slot_notify: Arc<Notify>,
    armed: bool,
}

impl SlotPermitGuard {
    pub(super) fn new(slot: Arc<EgressSlot>, slot_notify: Arc<Notify>) -> Self {
        Self {
            slot,
            slot_notify,
            armed: true,
        }
    }

    pub(super) fn finish_success(mut self, rtt_ms: f64, bytes: u64) {
        self.armed = false;
        let mut aimd = self
            .slot
            .aimd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_window = aimd.window();
        aimd.on_success(rtt_ms, bytes);
        let grew = aimd.window() > old_window;
        drop(aimd);
        if grew {
            // Window expanded by multiple permits; wake waiting tasks to saturate new capacity.
            self.slot_notify.notify_waiters();
        } else {
            self.slot_notify.notify_one();
        }
    }

    pub(super) fn finish_not_found(mut self, rtt_ms: f64) {
        self.armed = false;
        let mut aimd = self
            .slot
            .aimd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        aimd.on_not_found(rtt_ms);
        drop(aimd);
        self.slot_notify.notify_one();
    }

    pub(super) fn finish_throttle(mut self) {
        self.armed = false;
        let mut aimd = self
            .slot
            .aimd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        aimd.on_throttle();
        let circuit_open = aimd.is_circuit_open();
        drop(aimd);
        if circuit_open {
            self.slot_notify.notify_waiters();
        } else {
            self.slot_notify.notify_one();
        }
    }

    pub(super) fn finish_network_error(mut self) {
        self.armed = false;
        let mut aimd = self
            .slot
            .aimd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        aimd.on_network_error();
        let circuit_open = aimd.is_circuit_open();
        drop(aimd);
        if circuit_open {
            self.slot_notify.notify_waiters();
        } else {
            self.slot_notify.notify_one();
        }
    }

    pub(super) fn finish_idle_reset(mut self) {
        self.armed = false;
        let mut aimd = self
            .slot
            .aimd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        aimd.on_idle_connection_reset();
        let circuit_open = aimd.is_circuit_open();
        drop(aimd);
        if circuit_open {
            self.slot_notify.notify_waiters();
        } else {
            self.slot_notify.notify_one();
        }
    }
}

impl Drop for SlotPermitGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut aimd = self
                .slot
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            aimd.release_cancelled();
            drop(aimd);
            self.slot_notify.notify_one();
        }
    }
}

pub(super) struct ActiveHedgeGuard {
    active_hedges: Arc<AtomicUsize>,
}

impl Drop for ActiveHedgeGuard {
    fn drop(&mut self) {
        self.active_hedges.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn try_acquire_hedge_permit(
    active_hedges: &Arc<AtomicUsize>,
) -> Option<ActiveHedgeGuard> {
    let mut cur = active_hedges.load(Ordering::Acquire);
    while cur < MAX_ACTIVE_HEDGES {
        match active_hedges.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                return Some(ActiveHedgeGuard {
                    active_hedges: Arc::clone(active_hedges),
                });
            }
            Err(actual) => cur = actual,
        }
    }
    None
}
