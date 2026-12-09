pub mod aimd;
pub mod allowlist;

pub use aimd::{AimdConfig, AimdController, AimdPhase, EgressMetrics};
pub use allowlist::{validate_google_url, validate_wayback_url};

use crate::cache::{BbrWarmState, CacheManager};
use crate::error::{GehiError, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tracing::{debug, warn};
use wreq::{Client, Proxy, StatusCode};
use wreq_util::Emulation;

/// Computes a deterministic, redacted SHA-256 hex key for an egress slot's proxy URL
/// (or `"direct"` when no proxy is configured) so raw proxy credentials are never persisted.
pub fn egress_proxy_key(proxy_url: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(proxy_url.unwrap_or("direct").as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Redacts `user:pass@` or `user@` credentials from a proxy URL while keeping scheme, host, and port readable.
pub fn redact_proxy_url(raw: &str) -> String {
    if let Some(scheme_idx) = raw.find("://") {
        let auth_start = scheme_idx + 3;
        let rest = &raw[auth_start..];
        let auth_end_rel = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end_rel];
        if let Some(at_rel) = authority.rfind('@') {
            let mut out = String::with_capacity(raw.len());
            out.push_str(&raw[..auth_start]);
            out.push_str("***");
            out.push_str(&rest[at_rel..]);
            return out;
        }
        return raw.to_string();
    }

    // Handle schemeless proxy strings such as `user:pass@proxy.example.com:8080`.
    let auth_end = raw.find(['/', '?', '#']).unwrap_or(raw.len());
    if let Some(at_pos) = raw[..auth_end].rfind('@') {
        let mut out = String::with_capacity(raw.len());
        out.push_str("***");
        out.push_str(&raw[at_pos..]);
        return out;
    }

    raw.to_string()
}

fn redact_urls_in_text(text: &str) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(rel_scheme) = text[cursor..].find("://") {
        let auth_start = cursor + rel_scheme + 3;
        out.push_str(&text[cursor..auth_start]);
        let rest = &text[auth_start..];
        let auth_end_rel = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '/' | '?' | '#' | ')' | ']' | '}' | '"' | '\'' | ',' | ';'
                    )
            })
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end_rel];
        if let Some(at_rel) = authority.rfind('@') {
            out.push_str("***");
            out.push_str(&authority[at_rel..]);
        } else {
            out.push_str(authority);
        }
        cursor = auth_start + auth_end_rel;
    }
    out.push_str(&text[cursor..]);
    out
}

fn sanitize_error_text(text: &str, proxy_url: Option<&str>) -> String {
    let replaced = if let Some(raw_proxy) = proxy_url {
        let redacted = redact_proxy_url(raw_proxy);
        if redacted != raw_proxy && text.contains(raw_proxy) {
            text.replace(raw_proxy, &redacted)
        } else {
            text.to_string()
        }
    } else {
        text.to_string()
    };
    redact_urls_in_text(&replaced)
}

/// Configuration for a single egress (direct connection or proxy endpoint).
#[derive(Clone, Serialize, Deserialize)]
pub struct EgressConfig {
    pub name: String,
    pub proxy_url: Option<String>,
    pub connections: usize,
    pub min_concurrency: usize,
    pub initial_concurrency: usize,
    pub max_concurrency: usize,
    pub max_rps: Option<f64>,
}

impl std::fmt::Debug for EgressConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("EgressConfig")
            .field("name", &self.name)
            .field("proxy_url", &redacted_proxy)
            .field("connections", &self.connections)
            .field("min_concurrency", &self.min_concurrency)
            .field("initial_concurrency", &self.initial_concurrency)
            .field("max_concurrency", &self.max_concurrency)
            .field("max_rps", &self.max_rps)
            .finish()
    }
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            name: "direct".to_string(),
            proxy_url: None,
            connections: 8,
            min_concurrency: 16,
            initial_concurrency: 48,
            max_concurrency: 512,
            max_rps: None,
        }
    }
}

impl EgressConfig {
    pub fn direct() -> Self {
        Self::default()
    }

    pub fn with_proxy(name: impl Into<String>, proxy_url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            proxy_url: Some(proxy_url.into()),
            ..Self::default()
        }
    }
}

/// Outcome of an HTTP GET request through `EgressPool`.
#[derive(Debug, Clone)]
pub enum FetchOutcome {
    Bytes {
        data: Bytes,
        last_modified: Option<String>,
        status: u16,
    },
    NotModified,
    NotFound,
}

struct EgressSlot {
    config: EgressConfig,
    timeout: Duration,
    disable_system_proxy: bool,
    clients: Vec<RwLock<Client>>,
    /// Per-client generation counter (even = steady state, odd = rebuild in progress).
    /// Prevents N-way rebuild stampedes when many H2 streams hit GOAWAY/reset simultaneously.
    client_gens: Vec<AtomicU64>,
    next_client: AtomicUsize,
    aimd: Mutex<AimdController>,
}

impl EgressSlot {
    fn new(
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

    fn pick_client(&self) -> (usize, u64, Client) {
        let idx = self.next_client.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        let guard = self.clients[idx]
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = self.client_gens[idx].load(Ordering::Acquire);
        (idx, generation, guard.clone())
    }

    fn rebuild_client(&self, idx: usize, observed_gen: u64) -> bool {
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

struct SlotPermitGuard {
    slot: Arc<EgressSlot>,
    slot_notify: Arc<Notify>,
    armed: bool,
}

impl SlotPermitGuard {
    fn new(slot: Arc<EgressSlot>, slot_notify: Arc<Notify>) -> Self {
        Self {
            slot,
            slot_notify,
            armed: true,
        }
    }

    fn finish_success(mut self, rtt_ms: f64, bytes: u64) {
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

    fn finish_not_found(mut self, rtt_ms: f64) {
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

    fn finish_throttle(mut self) {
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

    fn finish_network_error(mut self) {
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

const MAX_ACTIVE_HEDGES: usize = 16;
const HEDGE_DELAY_MULTIPLIER: f64 = 2.2;
const HEDGE_DELAY_MIN_MS: f64 = 250.0;
const HEDGE_DELAY_MAX_MS: f64 = 1500.0;
const FAST_SLOT_RTT_RATIO: f64 = 1.5;
const GOODPUT_MIN_FLOOR_BPS: f64 = 1_024.0;
const COLD_START_GOODPUT_BPS: f64 = 64.0 * 1024.0;
const COLD_START_RTT_MS: f64 = 100.0;
/// 5% low-frequency recovery probing: every 20th multi-candidate routing pick probes a lower-scored healthy slot.
const RECOVERY_PROBE_INTERVAL: u64 = 20;
const BBR_WARM_START_MAX_AGE_SECS: i64 = 3600;
const BBR_PERSIST_MIN_REQUESTS: u64 = 16;

struct ActiveHedgeGuard {
    active_hedges: Arc<AtomicUsize>,
}

impl Drop for ActiveHedgeGuard {
    fn drop(&mut self) {
        self.active_hedges.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_hedge_permit(active_hedges: &Arc<AtomicUsize>) -> Option<ActiveHedgeGuard> {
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

enum SlotAttemptOutcome {
    Done(FetchOutcome),
    RetryableError(GehiError),
    FatalError(GehiError),
}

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

    /// Returns the lowest `rtt_ewma_ms` among healthy egress slots (ignoring slots with 0 samples,
    /// active cooldown, or open circuit breaker).
    pub fn fastest_healthy_rtt_ms(&self) -> Option<f64> {
        self.fastest_healthy_rtt_ms_at(Instant::now())
    }

    fn fastest_healthy_rtt_ms_at(&self, now: Instant) -> Option<f64> {
        let mut fastest: Option<f64> = None;
        for slot in &self.slots {
            let aimd = slot
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if aimd.is_circuit_open_at(now) || aimd.is_in_cooldown_at(now) {
                continue;
            }
            let rtt = aimd.rtt_ewma_ms();
            if rtt > 0.0 && rtt.is_finite() {
                fastest = Some(fastest.map_or(rtt, |cur| cur.min(rtt)));
            }
        }
        fastest
    }

    fn is_pool_throttled_at(&self, now: Instant) -> bool {
        self.slots.iter().any(|slot| {
            let aimd = slot
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            aimd.consecutive_throttles() > 0
                && (aimd.is_in_cooldown_at(now) || aimd.is_circuit_open_at(now))
        })
    }

    fn hedge_delay_for(&self, primary_slot_idx: usize, now: Instant) -> Option<Duration> {
        if self.slots.len() <= 1 || self.is_pool_throttled_at(now) {
            return None;
        }
        let fastest_rtt = self.fastest_healthy_rtt_ms_at(now)?;
        let fast_threshold = fastest_rtt * FAST_SLOT_RTT_RATIO;

        // Only arm a hedge timer if there is another healthy fast slot we could hedge onto.
        let has_fast_peer = self.slots.iter().enumerate().any(|(idx, slot)| {
            if idx == primary_slot_idx {
                return false;
            }
            let aimd = slot
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            !aimd.is_circuit_open_at(now)
                && !aimd.is_in_cooldown_at(now)
                && aimd.rtt_ewma_ms() > 0.0
                && aimd.rtt_ewma_ms() <= fast_threshold
        });
        if !has_fast_peer {
            return None;
        }

        let delay_ms = (fastest_rtt * HEDGE_DELAY_MULTIPLIER)
            .clamp(HEDGE_DELAY_MIN_MS, HEDGE_DELAY_MAX_MS) as u64;
        Some(Duration::from_millis(delay_ms))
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
                    let url = valid_urls[client_idx % valid_urls.len()].clone();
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
        });
    }

    /// Fetches `url` through the healthiest available egress slot with automatic failover
    /// and multi-egress tail-latency hedging.
    ///
    /// - Enforces `validate_google_url` unless constructed with `allow_custom_hosts = true`.
    /// - When `expect_binary` is `true`, detects soft-throttling (`200 OK` returning HTML
    ///   CAPTCHA/sorry pages) and fails over instead of returning corrupt payloads.
    /// - Fully cancellation-safe under `tokio::select!`.
    pub async fn fetch_bytes(
        &self,
        url: &str,
        if_modified_since: Option<&str>,
        expect_binary: bool,
    ) -> Result<FetchOutcome> {
        self.fetch_bytes_inner(url, if_modified_since, expect_binary, false)
            .await
    }

    /// Fetches `url` while strongly preferring healthy low-RTT egress slots
    /// (`rtt_ewma_ms <= 1.5 * fastest_rtt`) to avoid slow-node tail latency, falling back
    /// to any healthy slot if all fast slots are throttled or circuit-open.
    pub async fn fetch_bytes_prefer_fast(
        &self,
        url: &str,
        if_modified_since: Option<&str>,
        expect_binary: bool,
    ) -> Result<FetchOutcome> {
        self.fetch_bytes_inner(url, if_modified_since, expect_binary, true)
            .await
    }

    async fn fetch_bytes_inner(
        &self,
        url: &str,
        if_modified_since: Option<&str>,
        expect_binary: bool,
        prefer_fast: bool,
    ) -> Result<FetchOutcome> {
        if !self.allow_custom_hosts {
            validate_google_url(url)?;
        }

        let max_attempts = (self.max_retries + 1).max(self.slots.len());
        let mut tried_slots = vec![false; self.slots.len()];
        let mut last_error: Option<GehiError> = None;

        for attempt in 0..max_attempts {
            let (slot_idx, guard) = match self.acquire_slot(&tried_slots, prefer_fast).await {
                Ok(pair) => pair,
                Err(err) => return Err(last_error.unwrap_or(err)),
            };

            tried_slots[slot_idx] = true;
            let hedge_delay = self.hedge_delay_for(slot_idx, Instant::now());

            let primary_fut = self.execute_on_slot(
                slot_idx,
                guard,
                url,
                if_modified_since,
                expect_binary,
                attempt,
                max_attempts,
            );
            tokio::pin!(primary_fut);

            let outcome = if let Some(delay) = hedge_delay {
                tokio::select! {
                    biased;
                    res = &mut primary_fut => res,
                    _ = tokio::time::sleep(delay) => {
                        let now = Instant::now();
                        if !self.is_pool_throttled_at(now)
                            && let Some(_hedge_permit) = try_acquire_hedge_permit(&self.active_hedges)
                            && let Some((hedge_slot_idx, hedge_guard)) =
                                self.try_pick_hedge_slot(now, &tried_slots, slot_idx)
                        {
                            tried_slots[hedge_slot_idx] = true;
                            debug!(
                                primary_slot = %self.slots[slot_idx].config.name,
                                hedge_slot = %self.slots[hedge_slot_idx].config.name,
                                hedge_delay_ms = delay.as_millis() as u64,
                                "dispatching hedged duplicate request to faster egress slot"
                            );
                            let hedge_fut = self.execute_on_slot(
                                hedge_slot_idx,
                                hedge_guard,
                                url,
                                if_modified_since,
                                expect_binary,
                                attempt,
                                max_attempts,
                            );
                            tokio::pin!(hedge_fut);

                            tokio::select! {
                                p_res = &mut primary_fut => match p_res {
                                    SlotAttemptOutcome::Done(ok) => SlotAttemptOutcome::Done(ok),
                                    err_res => match hedge_fut.await {
                                        SlotAttemptOutcome::Done(ok) => SlotAttemptOutcome::Done(ok),
                                        _ => err_res,
                                    },
                                },
                                h_res = &mut hedge_fut => match h_res {
                                    SlotAttemptOutcome::Done(ok) => SlotAttemptOutcome::Done(ok),
                                    _ => primary_fut.await,
                                },
                            }
                        } else {
                            primary_fut.await
                        }
                    }
                }
            } else {
                primary_fut.await
            };

            match outcome {
                SlotAttemptOutcome::Done(ok) => return Ok(ok),
                SlotAttemptOutcome::RetryableError(err) => {
                    last_error = Some(err);
                }
                SlotAttemptOutcome::FatalError(err) => return Err(err),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            GehiError::network("all egress attempts exhausted without response")
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_on_slot(
        &self,
        slot_idx: usize,
        guard: SlotPermitGuard,
        url: &str,
        if_modified_since: Option<&str>,
        expect_binary: bool,
        attempt: usize,
        max_attempts: usize,
    ) -> SlotAttemptOutcome {
        let slot = Arc::clone(&self.slots[slot_idx]);
        let (client_idx, client_gen, client) = slot.pick_client();

        let mut current_url = url.to_owned();
        let mut redirects_followed = 0u8;
        let started = Instant::now();
        let send_res = loop {
            let mut req = client.get(&current_url);
            if let Some(ims) = if_modified_since {
                req = req.header("If-Modified-Since", ims);
            }

            let r = match req.send().await {
                Ok(r) => r,
                Err(err) => break Err(err),
            };

            // Esri Wayback deduplicates unchanged tiles across releases via HTTP 301
            // same-host redirects (e.g. Location: /arcgis/rest/services/world_imagery/.../tile/<older_release>/z/y/x).
            // Follow ONLY strictly allowlisted same-host Wayback tile redirects (max 3 hops);
            // all other 3xx (such as Google CAPTCHA/sorry redirects) remain treated as soft-blocks!
            if r.status().is_redirection()
                && redirects_followed < 3
                && let Some(loc) = r
                    .headers()
                    .get(wreq::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                && let Some(next_url) =
                    resolve_safe_wayback_redirect(&current_url, loc, self.allow_custom_hosts)
            {
                current_url = next_url;
                redirects_followed += 1;
                continue;
            }

            break Ok(r);
        };
        let resp = match send_res {
            Ok(r) => r,
            Err(err) => {
                if should_rebuild_client(&err) {
                    slot.rebuild_client(client_idx, client_gen);
                }
                guard.finish_network_error();
                let safe_err =
                    sanitize_error_text(&err.to_string(), slot.config.proxy_url.as_deref());
                let msg = format!(
                    "egress '{}' transport error on attempt {}/{}: {safe_err}",
                    slot.config.name,
                    attempt + 1,
                    max_attempts
                );
                warn!("{msg}");
                return SlotAttemptOutcome::RetryableError(GehiError::network(msg));
            }
        };

        let status = resp.status();
        let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;

        if status == StatusCode::NOT_MODIFIED {
            guard.finish_success(rtt_ms, 0);
            return SlotAttemptOutcome::Done(FetchOutcome::NotModified);
        }

        if status == StatusCode::NOT_FOUND {
            guard.finish_not_found(rtt_ms);
            return SlotAttemptOutcome::Done(FetchOutcome::NotFound);
        }

        if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            guard.finish_network_error();
            let msg = format!(
                "egress '{}' proxy authentication required (HTTP 407) on attempt {}/{}",
                slot.config.name,
                attempt + 1,
                max_attempts
            );
            warn!("{msg}");
            if self.slots.len() > 1 {
                return SlotAttemptOutcome::RetryableError(GehiError::network(msg));
            }
            return SlotAttemptOutcome::FatalError(GehiError::network(msg));
        }

        if status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::FORBIDDEN
            || status == StatusCode::SERVICE_UNAVAILABLE
            || status.is_redirection()
        {
            guard.finish_throttle();
            let msg = format!(
                "egress '{}' throttled/blocked with HTTP {} on attempt {}/{}",
                slot.config.name,
                status.as_u16(),
                attempt + 1,
                max_attempts
            );
            warn!("{msg}");
            return SlotAttemptOutcome::RetryableError(GehiError::rate_limited(msg));
        }

        if status.is_server_error() {
            guard.finish_network_error();
            let msg = format!(
                "egress '{}' upstream HTTP {} on attempt {}/{}",
                slot.config.name,
                status.as_u16(),
                attempt + 1,
                max_attempts
            );
            warn!("{msg}");
            return SlotAttemptOutcome::RetryableError(GehiError::network(msg));
        }

        if !status.is_success() {
            guard.finish_network_error();
            return SlotAttemptOutcome::FatalError(GehiError::network(format!(
                "egress '{}' unexpected HTTP status {} for {}",
                slot.config.name,
                status.as_u16(),
                url
            )));
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let last_modified = resp
            .headers()
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        let body = match resp.bytes().await {
            Ok(b) => b,
            Err(err) => {
                if should_rebuild_client(&err) {
                    slot.rebuild_client(client_idx, client_gen);
                }
                guard.finish_network_error();
                let safe_err =
                    sanitize_error_text(&err.to_string(), slot.config.proxy_url.as_deref());
                let msg = format!(
                    "egress '{}' body read error on attempt {}/{}: {safe_err}",
                    slot.config.name,
                    attempt + 1,
                    max_attempts
                );
                warn!("{msg}");
                return SlotAttemptOutcome::RetryableError(GehiError::network(msg));
            }
        };

        if expect_binary && is_html_soft_block(content_type.as_deref(), &body) {
            guard.finish_throttle();
            let msg = format!(
                "egress '{}' returned HTML soft-block payload (HTTP 200, content-type={:?}) on attempt {}/{}",
                slot.config.name,
                content_type,
                attempt + 1,
                max_attempts
            );
            warn!("{msg}");
            return SlotAttemptOutcome::RetryableError(GehiError::rate_limited(msg));
        }

        let total_rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
        guard.finish_success(total_rtt_ms, body.len() as u64);
        SlotAttemptOutcome::Done(FetchOutcome::Bytes {
            data: body,
            last_modified,
            status: status.as_u16(),
        })
    }

    async fn acquire_slot(
        &self,
        tried_slots: &[bool],
        prefer_fast: bool,
    ) -> Result<(usize, SlotPermitGuard)> {
        let mut waited_for_open_circuits = 0usize;
        loop {
            // Register waiter BEFORE attempting acquisition so concurrent permit releases
            // can never be missed and degrade into a 50ms sleep.
            let notified = self.slot_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let now = Instant::now();
            if let Some(choice) = self.try_pick_and_acquire(now, tried_slots, prefer_fast) {
                return Ok(choice);
            }

            // Compute shortest delay across all slots.
            let mut all_circuit_open = true;
            let mut min_wait = Duration::from_millis(200);
            for slot in &self.slots {
                let aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !aimd.is_circuit_open_at(now) {
                    all_circuit_open = false;
                }
                if let Some(d) = aimd.backoff_remaining_at(now) {
                    min_wait = min_wait.min(d);
                } else {
                    // Slot is merely at concurrency cap; wake immediately via `slot_notify`.
                    min_wait = min_wait.min(Duration::from_millis(50));
                }
            }

            if all_circuit_open {
                waited_for_open_circuits += 1;
                if waited_for_open_circuits > 1 {
                    return Err(GehiError::rate_limited(
                        "all egress slots have open circuit breakers due to throttling",
                    ));
                }
                // Cap wait so callers get a timely RateLimited error instead of stalling indefinitely.
                if min_wait > Duration::from_secs(5) {
                    return Err(GehiError::rate_limited(format!(
                        "all egress slots have open circuit breakers (next retry in {:.1}s)",
                        min_wait.as_secs_f64()
                    )));
                }
            }

            tokio::select! {
                biased;
                _ = &mut notified => {}
                _ = tokio::time::sleep(min_wait.max(Duration::from_millis(5))) => {}
            }
        }
    }

    fn try_pick_and_acquire(
        &self,
        now: Instant,
        tried_slots: &[bool],
        prefer_fast: bool,
    ) -> Option<(usize, SlotPermitGuard)> {
        // Fast path for single-egress pool: single mutex acquisition.
        if self.slots.len() == 1 {
            let mut aimd = self.slots[0]
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (acquired, reopened) = aimd.try_acquire_with_reopen_at(now);
            drop(aimd);
            if reopened {
                self.slot_notify.notify_waiters();
            }
            if acquired {
                return Some((
                    0,
                    SlotPermitGuard::new(Arc::clone(&self.slots[0]), Arc::clone(&self.slot_notify)),
                ));
            }
            return None;
        }

        // Tail-phase slow-node avoidance: when `prefer_fast` is enabled and at least one healthy
        // untried fast slot (`rtt_ewma_ms <= 1.5 * fastest_rtt`) exists, restrict selection to
        // fast slots (waiting briefly if fast slots are merely at concurrency cap, and falling
        // back to all slots only if every fast slot is throttled, circuit-open, or already tried).
        let fast_threshold = if prefer_fast {
            self.fastest_healthy_rtt_ms_at(now)
                .map(|r| r * FAST_SLOT_RTT_RATIO)
        } else {
            None
        };
        let restrict_to_fast = if let Some(threshold) = fast_threshold {
            self.slots.iter().enumerate().any(|(idx, slot)| {
                if tried_slots.get(idx).copied().unwrap_or(false) {
                    return false;
                }
                let aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                !aimd.is_circuit_open_at(now)
                    && !aimd.is_in_cooldown_at(now)
                    && aimd.rtt_ewma_ms() > 0.0
                    && aimd.rtt_ewma_ms() <= threshold
            })
        } else {
            false
        };

        // Two passes: prefer untried slots first for clean failover; fall back to any healthy slot.
        for prefer_untried in [true, false] {
            struct Candidate {
                idx: usize,
                score: f64,
                avail: usize,
                rtt: f64,
                is_cold: bool,
            }

            let mut candidates: Vec<Candidate> = Vec::with_capacity(self.slots.len());
            let mut max_measured_goodput: f64 = 0.0;
            let mut min_measured_rtt: Option<f64> = None;

            for (idx, slot) in self.slots.iter().enumerate() {
                if prefer_untried && tried_slots.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                let aimd = slot
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let raw_rtt = aimd.rtt_ewma_ms();
                if restrict_to_fast
                    && let Some(threshold) = fast_threshold
                    && (raw_rtt <= 0.0 || raw_rtt > threshold)
                {
                    continue;
                }
                let avail = aimd.available_permits_at(now);
                if avail == 0 {
                    continue;
                }
                let window = aimd.window().max(1);
                let headroom_ratio = (avail as f64) / (window as f64);
                let penalty = aimd.error_penalty().max(1.0);
                let is_cold = raw_rtt <= 0.0;

                if is_cold {
                    candidates.push(Candidate {
                        idx,
                        score: headroom_ratio / penalty,
                        avail,
                        rtt: COLD_START_RTT_MS,
                        is_cold: true,
                    });
                } else {
                    let goodput = aimd.goodput_bps().max(GOODPUT_MIN_FLOOR_BPS);
                    let rtt = raw_rtt.max(1.0);
                    max_measured_goodput = max_measured_goodput.max(goodput);
                    min_measured_rtt = Some(min_measured_rtt.map_or(rtt, |cur| cur.min(rtt)));
                    // Goodput-RTT-Error joint routing score:
                    // score = (goodput_bps.max(min_floor) / (rtt_ewma_ms.max(1.0) * error_penalty)) * headroom_ratio
                    let score = (goodput / (rtt * penalty)) * headroom_ratio;
                    candidates.push(Candidate {
                        idx,
                        score,
                        avail,
                        rtt,
                        is_cold: false,
                    });
                }
            }

            // Clean cold-start fallback: scale unmeasured slots against the pool's neutral/peer
            // baseline so new slots always receive initial traffic to establish goodput/RTT EWMA.
            let cold_base = max_measured_goodput.max(COLD_START_GOODPUT_BPS)
                / min_measured_rtt.unwrap_or(COLD_START_RTT_MS).max(1.0);
            for cand in &mut candidates {
                if cand.is_cold {
                    cand.score *= cold_base;
                }
            }

            if !candidates.is_empty() {
                let mut best_pos = 0usize;
                for i in 1..candidates.len() {
                    let a = &candidates[i];
                    let b = &candidates[best_pos];
                    let better = if a.is_cold != b.is_cold && (a.score - b.score).abs() < 1e-9 {
                        // Prefer unmeasured slot over already-measured peer on tied baseline score
                        // so cold slots always get initial traffic.
                        a.is_cold
                    } else if (a.score - b.score).abs() < 1e-9 {
                        a.avail > b.avail || (a.avail == b.avail && a.rtt < b.rtt)
                    } else {
                        a.score > b.score
                    };
                    if better {
                        best_pos = i;
                    }
                }

                // 5% low-frequency recovery probing: every 20th multi-candidate routing pick
                // (when not in strict tail-phase `restrict_to_fast` mode), route 1 probe request
                // to a lower-scored healthy non-circuit-open slot so it can refresh its EWMA
                // goodput/RTT and smoothly reclaim traffic once healthy again.
                let chosen_pos = if !restrict_to_fast && candidates.len() >= 2 {
                    let pick_seq = self
                        .pick_counter
                        .fetch_add(1, Ordering::Relaxed)
                        .wrapping_add(1);
                    if pick_seq.is_multiple_of(RECOVERY_PROBE_INTERVAL) {
                        let non_best: Vec<usize> = (0..candidates.len())
                            .filter(|&pos| pos != best_pos)
                            .collect();
                        let probe_bucket =
                            ((pick_seq / RECOVERY_PROBE_INTERVAL).saturating_sub(1)) as usize;
                        non_best[probe_bucket % non_best.len()]
                    } else {
                        best_pos
                    }
                } else {
                    best_pos
                };

                let idx = candidates[chosen_pos].idx;
                let mut aimd = self.slots[idx]
                    .aimd
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (acquired, reopened) = aimd.try_acquire_with_reopen_at(now);
                drop(aimd);
                if reopened {
                    self.slot_notify.notify_waiters();
                }
                if acquired {
                    return Some((
                        idx,
                        SlotPermitGuard::new(
                            Arc::clone(&self.slots[idx]),
                            Arc::clone(&self.slot_notify),
                        ),
                    ));
                }
            }

            if restrict_to_fast {
                // Fast slots are healthy and untried, merely at concurrency cap right now:
                // return None so `acquire_slot` wakes on `slot_notify` instead of spilling to a slow node.
                return None;
            }
        }

        None
    }

    fn try_pick_hedge_slot(
        &self,
        now: Instant,
        tried_slots: &[bool],
        primary_slot_idx: usize,
    ) -> Option<(usize, SlotPermitGuard)> {
        let fastest_rtt = self.fastest_healthy_rtt_ms_at(now)?;
        let fast_threshold = fastest_rtt * FAST_SLOT_RTT_RATIO;
        let primary_rtt = {
            let aimd = self.slots[primary_slot_idx]
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            aimd.rtt_ewma_ms()
        };

        let mut best: Option<(usize, f64, f64)> = None;
        for (idx, slot) in self.slots.iter().enumerate() {
            if idx == primary_slot_idx || tried_slots.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let aimd = slot
                .aimd
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let avail = aimd.available_permits_at(now);
            if avail == 0 {
                continue;
            }
            let rtt = aimd.rtt_ewma_ms();
            if rtt <= 0.0 || rtt > fast_threshold {
                continue;
            }
            // Only hedge onto a slot that is genuinely faster (or fast when primary is unmeasured).
            if primary_rtt > 0.0 && rtt >= primary_rtt && primary_rtt <= fast_threshold {
                continue;
            }
            let score = (avail as f64) / rtt.max(1.0);
            let better = match best {
                None => true,
                Some((_, best_score, best_rtt)) => {
                    score > best_score || ((score - best_score).abs() < 1e-9 && rtt < best_rtt)
                }
            };
            if better {
                best = Some((idx, score, rtt));
            }
        }

        let (idx, _, _) = best?;
        let mut aimd = self.slots[idx]
            .aimd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (acquired, reopened) = aimd.try_acquire_with_reopen_at(now);
        drop(aimd);
        if reopened {
            self.slot_notify.notify_waiters();
        }
        if acquired {
            Some((
                idx,
                SlotPermitGuard::new(Arc::clone(&self.slots[idx]), Arc::clone(&self.slot_notify)),
            ))
        } else {
            None
        }
    }
}

/// Detects HTTP 200 HTML soft-block pages (CAPTCHA / sorry pages) when binary payloads are expected.
pub fn is_html_soft_block(content_type: Option<&str>, body: &[u8]) -> bool {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("text/html") || lower.contains("application/xhtml") {
            return true;
        }
    }

    // Strip optional UTF-8 BOM and leading ASCII whitespace.
    let mut slice = body;
    if let Some(stripped) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = stripped;
    }
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }

    let head_len = slice.len().min(32);
    let head: Vec<u8> = slice[..head_len]
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();

    head.starts_with(b"<!doctype")
        || head.starts_with(b"<html")
        || head.starts_with(b"<head")
        || head.starts_with(b"<body")
        || head.starts_with(b"<!--")
}

fn resolve_safe_wayback_redirect(
    current_url: &str,
    location: &str,
    allow_custom_hosts: bool,
) -> Option<String> {
    let base = url::Url::parse(current_url).ok()?;
    let target = base.join(location.trim()).ok()?;
    if base.host_str() == Some("wayback.maptiles.arcgis.com")
        && target.host_str() == Some("wayback.maptiles.arcgis.com")
        && validate_wayback_url(target.as_str()).is_ok()
    {
        return Some(target.into());
    }
    if allow_custom_hosts
        && base.host_str() == target.host_str()
        && base.port_or_known_default() == target.port_or_known_default()
        && target.path().contains("/tile/")
    {
        return Some(target.into());
    }
    None
}

fn should_rebuild_client(err: &wreq::Error) -> bool {
    if err.is_tls() || err.is_connection_reset() {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("goaway")
        || msg.contains("tls")
        || msg.contains("broken pipe")
        || msg.contains("connection closed")
}
