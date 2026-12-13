mod routing;
mod slot;

use self::slot::EgressSlot;
use super::EgressConfig;
use super::aimd::{AimdConfig, EgressMetrics};
use super::allowlist::{validate_google_url, validate_wayback_url};
use super::redact::egress_proxy_key;
use crate::cache::{BbrWarmState, CacheManager};
use crate::error::{GehiError, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tracing::{debug, warn};

const BBR_WARM_START_MAX_AGE_SECS: i64 = 3600;
const BBR_PERSIST_MIN_REQUESTS: u64 = 16;

/// Multi-egress HTTP/2 transport pool with per-egress BBR-inspired AIMD congestion control,
/// automatic failover, strict Google Keyhole URL allowlisting, and soft-block detection.
pub struct EgressPool {
    slots: Vec<Arc<EgressSlot>>,
    slot_notify: Arc<Notify>,
    active_hedges: Arc<AtomicUsize>,
    pick_counter: AtomicU64,
    max_retries: usize,
    allow_custom_hosts: bool,
}

impl EgressPool {
    /// Creates a production `EgressPool` enforcing the strict Google Keyhole URL allowlist.
    pub fn new(egresses: Vec<EgressConfig>, timeout: Duration, max_retries: usize) -> Result<Self> {
        Self::build(egresses, timeout, max_retries, false, false, None)
    }

    /// Creates an `EgressPool` with custom options (used for local mock HTTP server tests).
    pub fn with_options(
        egresses: Vec<EgressConfig>,
        timeout: Duration,
        max_retries: usize,
        allow_custom_hosts: bool,
        disable_system_proxy: bool,
        aimd_overrides: Option<AimdConfig>,
    ) -> Result<Self> {
        Self::build(
            egresses,
            timeout,
            max_retries,
            allow_custom_hosts,
            disable_system_proxy,
            aimd_overrides,
        )
    }

    fn build(
        egresses: Vec<EgressConfig>,
        timeout: Duration,
        max_retries: usize,
        allow_custom_hosts: bool,
        disable_system_proxy: bool,
        aimd_overrides: Option<AimdConfig>,
    ) -> Result<Self> {
        if egresses.is_empty() {
            return Err(GehiError::invalid_input(
                "EgressPool requires at least one EgressConfig",
            ));
        }

        let mut slots = Vec::with_capacity(egresses.len());
        for cfg in egresses {
            slots.push(Arc::new(EgressSlot::new(
                cfg,
                timeout,
                disable_system_proxy,
                aimd_overrides.clone(),
            )?));
        }

        Ok(Self {
            slots,
            slot_notify: Arc::new(Notify::new()),
            active_hedges: Arc::new(AtomicUsize::new(0)),
            pick_counter: AtomicU64::new(0),
            max_retries,
            allow_custom_hosts,
        })
    }

    /// Number of configured egress slots.
    pub fn egress_count(&self) -> usize {
        self.slots.len()
    }

    /// Sum of effective `max_concurrency` across all configured egress slots.
    pub fn total_max_concurrency(&self) -> usize {
        self.slots
            .iter()
            .map(|slot| {
                let min_c = slot.config.min_concurrency.max(1);
                slot.config.max_concurrency.max(min_c)
            })
            .sum()
    }

    /// Returns a snapshot of AIMD and traffic metrics for every egress slot.
    pub fn metrics(&self) -> Vec<EgressMetrics> {
        let now = Instant::now();
        self.slots
            .iter()
            .map(|slot| {
                let aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                aimd.snapshot_at(now)
            })
            .collect()
    }

    /// Loads persisted BBR warm-start states (< 1h old) from `cache` (`meta.sqlite`) for all
    /// configured egress slots and seeds each matching slot's concurrency window to `0.6 * steady_window`.
    pub fn warm_start_from_cache(&self, cache: &CacheManager) {
        for slot in &self.slots {
            let proxy_key = egress_proxy_key(slot.config.proxy_url.as_deref());
            if let Some(state) = cache.load_bbr_state(&proxy_key, BBR_WARM_START_MAX_AGE_SECS) {
                let mut aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                aimd.apply_warm_start(state.steady_window, state.min_rtt_ms);
                debug!(
                    egress = %slot.config.name,
                    seeded_window = aimd.window(),
                    saved_steady_window = state.steady_window,
                    min_rtt_ms = state.min_rtt_ms,
                    "applied BBR cross-session warm-start from meta.sqlite"
                );
            }
        }
    }

    /// Persists BBR steady-state window and minimum RTT to `cache` (`meta.sqlite`) for every
    /// egress slot that has completed at least 16 requests with a valid `min_rtt_ms`.
    pub fn persist_bbr_state(&self, cache: &CacheManager) {
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        for slot in &self.slots {
            let (total_requests, steady_window, min_rtt_ms) = {
                let aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (aimd.total_requests(), aimd.window(), aimd.rtt_min_ms())
            };

            if total_requests < BBR_PERSIST_MIN_REQUESTS
                || !min_rtt_ms.is_finite()
                || min_rtt_ms <= 0.0
            {
                continue;
            }

            let state = BbrWarmState {
                proxy_key: egress_proxy_key(slot.config.proxy_url.as_deref()),
                steady_window,
                min_rtt_ms,
                updated_at,
            };
            if let Err(err) = cache.save_bbr_state(&state) {
                warn!(
                    egress = %slot.config.name,
                    error = %err,
                    "failed to persist BBR warm-start state to meta.sqlite"
                );
            }
        }
    }

    /// Non-blocking variant of [`Self::persist_bbr_state`] that enqueues BBR state onto the
    /// single-writer SQLite WAL actor without blocking Tokio worker threads. Callers should follow
    /// with `cache.flush().await` to guarantee durability.
    pub fn enqueue_bbr_state(&self, cache: &CacheManager) {
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        for slot in &self.slots {
            let (total_requests, steady_window, min_rtt_ms) = {
                let aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (aimd.total_requests(), aimd.window(), aimd.rtt_min_ms())
            };

            if total_requests < BBR_PERSIST_MIN_REQUESTS
                || !min_rtt_ms.is_finite()
                || min_rtt_ms <= 0.0
            {
                continue;
            }

            let state = BbrWarmState {
                proxy_key: egress_proxy_key(slot.config.proxy_url.as_deref()),
                steady_window,
                min_rtt_ms,
                updated_at,
            };
            if let Err(err) = cache.enqueue_bbr_state(&state) {
                warn!(
                    egress = %slot.config.name,
                    error = %err,
                    "failed to enqueue BBR warm-start state to meta.sqlite"
                );
            }
        }
    }

    /// Fires non-blocking background lightweight `HEAD` requests on idle clients to pre-warm
    /// DNS, TCP, TLS, and HTTP/2 connections without blocking callers or perturbing AIMD metrics.
    pub fn spawn_prewarm(&self, urls: Vec<String>) {
        if urls.is_empty() {
            return;
        }
        let valid_urls: Vec<String> = if self.allow_custom_hosts {
            urls
        } else {
            urls.into_iter()
                .filter(|u| validate_google_url(u).is_ok() || validate_wayback_url(u).is_ok())
                .collect()
        };
        if valid_urls.is_empty() {
            return;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let slots = self.slots.clone();
        handle.spawn(async move {
            let now = Instant::now();
            for slot in slots {
                let is_idle_and_healthy = {
                    let aimd = slot
                        .aimd
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    aimd.inflight() == 0
                        && !aimd.is_circuit_open_at(now)
                        && !aimd.is_in_cooldown_at(now)
                };
                if !is_idle_and_healthy {
                    continue;
                }

                for (client_idx, client_lock) in slot.clients.iter().enumerate() {
                    let client = client_lock
                        .read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    for url in &valid_urls {
                        let client = client.clone();
                        let url = url.clone();
                        let egress_name = slot.config.name.clone();
                        tokio::spawn(async move {
                            let res = client
                                .head(&url)
                                .timeout(Duration::from_secs(5))
                                .send()
                                .await;
                            match res {
                                Ok(resp) => {
                                    debug!(
                                        egress = %egress_name,
                                        client_idx,
                                        status = resp.status().as_u16(),
                                        "pre-warmed egress client connection"
                                    );
                                }
                                Err(err) => {
                                    debug!(
                                        egress = %egress_name,
                                        client_idx,
                                        error = %err,
                                        "pre-warm request failed (ignored)"
                                    );
                                }
                            }
                        });
                    }
                }
            }
        });
    }
}
