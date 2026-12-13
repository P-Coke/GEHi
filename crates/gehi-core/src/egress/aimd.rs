use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const MIN_WINDOW_SAMPLES: u64 = 8;
const STARTUP_MIN_EVAL_TICKS: u32 = 3;
const STARTUP_RISING_RATIO: f64 = 0.94;
const PLATEAU_RATIO: f64 = 0.94;
const PLATEAU_CONSECUTIVE_WINDOWS: u32 = 3;
const BDP_HEADROOM_FACTOR: f64 = 1.35;
const CRUISE_PROBE_INTERVAL: Duration = Duration::from_secs(3);
const CRUISE_PROBE_BREAKOUT_RATIO: f64 = 1.03;
const GOODPUT_EWMA_ALPHA: f64 = 0.25;
const ERROR_PENALTY_THROTTLE_MULT: f64 = 2.0;
const ERROR_PENALTY_NETERR_MULT: f64 = 1.5;
const ERROR_PENALTY_DECAY_FACTOR: f64 = 0.85;
const ERROR_PENALTY_MAX: f64 = 64.0;

fn default_error_penalty() -> f64 {
    1.0
}

/// Operating phase of the BBR-inspired congestion controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AimdPhase {
    /// Fast multiplicative startup probing until throughput plateaus or the RTT knee is reached.
    #[default]
    Startup,
    /// BDP-locked steady state with periodic gentle upward probing.
    Cruise,
}

/// Configuration for an autonomous per-egress BBR-inspired AIMD congestion & anti-throttling controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AimdConfig {
    pub min_concurrency: usize,
    pub initial_concurrency: usize,
    pub max_concurrency: usize,
    pub rtt_knee_factor: f64,
    pub max_rps: Option<f64>,
    pub circuit_breaker_threshold: u32,
    pub base_cooldown_ms: u64,
    pub max_cooldown_ms: u64,
    pub circuit_open_ms: u64,
    pub ramp_interval_ms: u64,
}

impl Default for AimdConfig {
    fn default() -> Self {
        Self {
            min_concurrency: 16,
            initial_concurrency: 48,
            max_concurrency: 512,
            rtt_knee_factor: 2.2,
            max_rps: None,
            circuit_breaker_threshold: 5,
            base_cooldown_ms: 1_000,
            max_cooldown_ms: 30_000,
            circuit_open_ms: 60_000,
            ramp_interval_ms: 300,
        }
    }
}

/// Point-in-time telemetry snapshot for a single egress slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EgressMetrics {
    pub name: String,
    pub window: usize,
    pub inflight: usize,
    pub available_permits: usize,
    pub rtt_min_ms: f64,
    pub rtt_ewma_ms: f64,
    pub bytes_per_sec: f64,
    #[serde(default)]
    pub goodput_bps: f64,
    #[serde(default = "default_error_penalty")]
    pub error_penalty: f64,
    #[serde(default)]
    pub peak_bytes_per_sec: f64,
    #[serde(default)]
    pub phase: AimdPhase,
    pub consecutive_throttles: u32,
    pub in_cooldown: bool,
    pub circuit_open: bool,
    pub total_requests: u64,
    pub throttle_events: u64,
    pub not_found_events: u64,
    pub network_error_events: u64,
    pub total_bytes: u64,
}

/// Autonomous per-egress BBR-inspired AIMD congestion & anti-throttling state machine.
///
/// Features:
/// - **Phase A (Startup / Fast Probe)**: Evaluated every `ramp_interval_ms` (default 300ms,
///   requiring at least 8 samples). While no throttle has occurred, `rtt_ewma_ms <= rtt_min_ms * 1.8`,
///   and throughput is still rising (`current_bps >= peak_bps * 0.94` or within the first 3 ticks),
///   ramps aggressively by `step = max(window / 4, 8)` up to `max_concurrency`.
/// - **Phase B (Cruise & Periodic Probe)**: Once throughput plateaus (3 consecutive windows
///   `< peak_bps * 0.94`) OR `rtt_ewma_ms > rtt_min_ms * rtt_knee_factor`, transitions to Cruise
///   and locks to the estimated BDP window `ceil(peak_rps * (rtt_min_ms / 1000) * 1.35)` clamped
///   within `[min_concurrency, max_concurrency]`. Every 3s in Cruise without throttles, performs
///   a single-window gentle probe `+max(4, window / 10)` to adapt upward if node bandwidth grows.
/// - Zero window penalty on HTTP 404 (`on_not_found`).
/// - Multiplicative decrease (`W = max(min, W / 2)`), immediate exit from Startup, and jittered
///   exponential cooldown on throttle (429/403/503/3xx/HTML soft-block).
/// - Circuit breaker opens after `circuit_breaker_threshold` consecutive throttles (default 5).
/// - Optional token-bucket RPS cap (`max_rps`).
#[derive(Debug)]
pub struct AimdController {
    name: String,
    config: AimdConfig,
    phase: AimdPhase,
    window: usize,
    inflight: usize,
    rtt_min_ms: f64,
    rtt_ewma_ms: f64,
    goodput_bps: f64,
    error_penalty: f64,
    bytes_per_sec: f64,
    prev_bytes_per_sec: f64,
    peak_bytes_per_sec: f64,
    best_window_for_peak: usize,
    peak_rps: f64,
    window_bytes: u64,
    window_requests: u64,
    window_started_at: Instant,
    startup_eval_ticks: u32,
    plateau_ticks: u32,
    last_cruise_probe_at: Instant,
    cruise_probe_active: bool,
    pre_probe_window: usize,
    cooldown_until: Option<Instant>,
    consecutive_throttles: u32,
    consecutive_network_errors: u32,
    circuit_open_until: Option<Instant>,
    total_requests: u64,
    throttle_events: u64,
    not_found_events: u64,
    network_error_events: u64,
    total_bytes: u64,
    rps_tokens: f64,
    rps_last_refill: Instant,
    rng_state: u64,
}

impl AimdController {
    pub fn new(name: impl Into<String>, config: AimdConfig) -> Self {
        Self::new_at(name, config, Instant::now())
    }

    pub fn new_at(name: impl Into<String>, mut config: AimdConfig, now: Instant) -> Self {
        let name = name.into();
        config.min_concurrency = config.min_concurrency.max(1);
        config.max_concurrency = config.max_concurrency.max(config.min_concurrency);
        config.initial_concurrency = config
            .initial_concurrency
            .clamp(config.min_concurrency, config.max_concurrency);
        if config.rtt_knee_factor < 1.0 || !config.rtt_knee_factor.is_finite() {
            config.rtt_knee_factor = 2.2;
        }
        if config.circuit_breaker_threshold == 0 {
            config.circuit_breaker_threshold = 5;
        }
        if config.ramp_interval_ms == 0 {
            config.ramp_interval_ms = 300;
        }

        // Seed deterministic lightweight PRNG from egress name.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for b in name.bytes() {
            seed = seed.wrapping_mul(0x1000_0000_01b3) ^ u64::from(b);
        }
        if seed == 0 {
            seed = 0xdead_beef_cafe_babe;
        }

        let initial_rps_tokens = config
            .max_rps
            .map(|rps| rps.clamp(1.0, 10.0))
            .unwrap_or(0.0);
        let initial_window = config.initial_concurrency;

        Self {
            name,
            config,
            phase: AimdPhase::Startup,
            window: initial_window,
            inflight: 0,
            rtt_min_ms: 0.0,
            rtt_ewma_ms: 0.0,
            goodput_bps: 0.0,
            error_penalty: 1.0,
            bytes_per_sec: 0.0,
            prev_bytes_per_sec: 0.0,
            peak_bytes_per_sec: 0.0,
            best_window_for_peak: initial_window,
            peak_rps: 0.0,
            window_bytes: 0,
            window_requests: 0,
            window_started_at: now,
            startup_eval_ticks: 0,
            plateau_ticks: 0,
            last_cruise_probe_at: now,
            cruise_probe_active: false,
            pre_probe_window: initial_window,
            cooldown_until: None,
            consecutive_throttles: 0,
            consecutive_network_errors: 0,
            circuit_open_until: None,
            total_requests: 0,
            throttle_events: 0,
            not_found_events: 0,
            network_error_events: 0,
            total_bytes: 0,
            rps_tokens: initial_rps_tokens,
            rps_last_refill: now,
            rng_state: seed,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn phase(&self) -> AimdPhase {
        self.phase
    }

    pub fn window(&self) -> usize {
        self.window
    }

    pub fn inflight(&self) -> usize {
        self.inflight
    }

    pub fn rtt_min_ms(&self) -> f64 {
        self.rtt_min_ms
    }

    pub fn rtt_ewma_ms(&self) -> f64 {
        self.rtt_ewma_ms
    }

    pub fn bytes_per_sec(&self) -> f64 {
        self.bytes_per_sec
    }

    pub fn goodput_bps(&self) -> f64 {
        self.goodput_bps
    }

    pub fn error_penalty(&self) -> f64 {
        self.error_penalty
    }

    pub fn total_requests(&self) -> u64 {
        self.total_requests
    }

    /// Applies cross-session BBR warm-start state: seeds concurrency window to
    /// `round(steady_window * 0.6)` clamped to `[min_concurrency, max_concurrency]`,
    /// and seeds `rtt_min_ms` when `min_rtt_ms > 0`.
    pub fn apply_warm_start(&mut self, steady_window: usize, min_rtt_ms: f64) {
        let seeded = ((steady_window as f64) * 0.6).round() as usize;
        self.window = seeded.clamp(self.config.min_concurrency, self.config.max_concurrency);
        self.best_window_for_peak = self.window;
        self.pre_probe_window = self.window;
        if min_rtt_ms.is_finite() && min_rtt_ms > 0.0 {
            self.rtt_min_ms = min_rtt_ms;
        }
    }

    pub fn peak_bytes_per_sec(&self) -> f64 {
        self.peak_bytes_per_sec
    }

    pub fn consecutive_throttles(&self) -> u32 {
        self.consecutive_throttles
    }

    pub fn is_in_cooldown(&self) -> bool {
        self.is_in_cooldown_at(Instant::now())
    }

    pub fn is_in_cooldown_at(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    pub fn is_circuit_open(&self) -> bool {
        self.is_circuit_open_at(Instant::now())
    }

    pub fn is_circuit_open_at(&self, now: Instant) -> bool {
        self.circuit_open_until.is_some_and(|until| now < until)
    }

    /// Returns how long until this slot may accept a new request, or `None` if ready right now
    /// (subject to `inflight < window`).
    pub fn backoff_remaining_at(&self, now: Instant) -> Option<Duration> {
        let mut max_wait: Option<Duration> = None;

        if let Some(until) = self.circuit_open_until
            && now < until
        {
            max_wait = Some(until.duration_since(now));
        }

        if let Some(until) = self.cooldown_until
            && now < until
        {
            let d = until.duration_since(now);
            max_wait = Some(max_wait.map_or(d, |cur| cur.max(d)));
        }

        if let Some(max_rps) = self.config.max_rps
            && max_rps > 0.0
        {
            let elapsed = now
                .saturating_duration_since(self.rps_last_refill)
                .as_secs_f64();
            let projected = (self.rps_tokens + elapsed * max_rps).min(max_rps.max(1.0));
            if projected < 1.0 {
                let needed_secs = (1.0 - projected) / max_rps;
                let d = Duration::from_secs_f64(needed_secs.max(0.001));
                max_wait = Some(max_wait.map_or(d, |cur| cur.max(d)));
            }
        }

        max_wait
    }

    /// Returns available concurrency permits if slot is healthy and not rate-limited.
    pub fn available_permits_at(&self, now: Instant) -> usize {
        if self.backoff_remaining_at(now).is_some() {
            return 0;
        }
        self.window.saturating_sub(self.inflight)
    }

    /// Attempts to acquire one inflight permit right now.
    pub fn try_acquire(&mut self) -> bool {
        self.try_acquire_at(Instant::now())
    }

    pub fn try_acquire_at(&mut self, now: Instant) -> bool {
        self.try_acquire_with_reopen_at(now).0
    }

    /// Attempts to acquire one inflight permit, returning `(acquired, reopened)` where
    /// `reopened` is `true` if an expired cooldown or circuit breaker was just cleared.
    pub(crate) fn try_acquire_with_reopen_at(&mut self, now: Instant) -> (bool, bool) {
        let mut reopened = false;
        // Auto-clear expired circuit breaker / cooldown so half-open probing can resume.
        if let Some(until) = self.circuit_open_until
            && now >= until
        {
            self.circuit_open_until = None;
            self.consecutive_throttles = 0;
            self.consecutive_network_errors = 0;
            self.window = self.config.min_concurrency;
            self.best_window_for_peak = self.window;
            self.phase = AimdPhase::Cruise;
            self.cruise_probe_active = false;
            self.last_cruise_probe_at = now;
            reopened = true;
        }
        if let Some(until) = self.cooldown_until
            && now >= until
        {
            self.cooldown_until = None;
            reopened = true;
        }

        if self.is_circuit_open_at(now) || self.is_in_cooldown_at(now) {
            return (false, reopened);
        }
        if self.inflight >= self.window {
            return (false, reopened);
        }

        if let Some(max_rps) = self.config.max_rps
            && max_rps > 0.0
        {
            let elapsed = now
                .saturating_duration_since(self.rps_last_refill)
                .as_secs_f64();
            let burst = max_rps.max(1.0);
            self.rps_tokens = (self.rps_tokens + elapsed * max_rps).min(burst);
            self.rps_last_refill = now;
            if self.rps_tokens < 1.0 {
                return (false, reopened);
            }
            self.rps_tokens -= 1.0;
        }

        self.inflight += 1;
        (true, reopened)
    }

    /// Releases a previously acquired permit if the request was cancelled before completing.
    pub fn release_cancelled(&mut self) {
        self.inflight = self.inflight.saturating_sub(1);
    }

    /// Records a successful response (`200 OK` or `304 Not Modified`).
    pub fn on_success(&mut self, rtt_ms: f64, bytes: u64) {
        self.on_success_at(Instant::now(), rtt_ms, bytes);
    }

    pub fn on_success_at(&mut self, now: Instant, rtt_ms: f64, bytes: u64) {
        self.inflight = self.inflight.saturating_sub(1);
        self.total_requests += 1;
        self.total_bytes += bytes;
        self.consecutive_throttles = 0;
        self.consecutive_network_errors = 0;

        let rtt = if rtt_ms.is_finite() && rtt_ms > 0.0 {
            rtt_ms
        } else {
            0.1
        };

        if self.rtt_min_ms == 0.0 || rtt < self.rtt_min_ms {
            self.rtt_min_ms = rtt;
        }
        if self.rtt_ewma_ms == 0.0 {
            self.rtt_ewma_ms = rtt;
        } else {
            const ALPHA: f64 = 0.2;
            self.rtt_ewma_ms = ALPHA * rtt + (1.0 - ALPHA) * self.rtt_ewma_ms;
        }

        if bytes > 0 {
            let req_bps = (bytes as f64) / (rtt / 1000.0);
            if req_bps.is_finite() && req_bps > 0.0 {
                if self.goodput_bps <= 0.0 {
                    self.goodput_bps = req_bps;
                } else {
                    self.goodput_bps = GOODPUT_EWMA_ALPHA * req_bps
                        + (1.0 - GOODPUT_EWMA_ALPHA) * self.goodput_bps;
                }
            }
        }

        // Smoothly decay error_penalty toward 1.0 on healthy successes.
        if self.error_penalty > 1.0 {
            let decayed = 1.0 + (self.error_penalty - 1.0) * ERROR_PENALTY_DECAY_FACTOR;
            self.error_penalty = if decayed < 1.001 { 1.0 } else { decayed };
        }

        self.window_bytes += bytes;
        self.window_requests += 1;

        let elapsed = now.saturating_duration_since(self.window_started_at);
        if elapsed >= Duration::from_millis(self.config.ramp_interval_ms)
            && self.window_requests >= MIN_WINDOW_SAMPLES
        {
            let secs = elapsed.as_secs_f64().max(0.001);
            let current_bps = self.window_bytes as f64 / secs;
            let current_rps = self.window_requests as f64 / secs;
            let prev_peak_bps = self.peak_bytes_per_sec;

            if current_bps > self.peak_bytes_per_sec {
                self.peak_bytes_per_sec = current_bps;
                self.best_window_for_peak = self.window;
            }
            if current_rps > self.peak_rps {
                self.peak_rps = current_rps;
            }

            match self.phase {
                AimdPhase::Startup => {
                    // BBR-style bandwidth-plateau detection: never exit Startup on RTT alone
                    // while throughput is still scaling (proxy queues naturally raise loaded RTT
                    // to 2-2.5x rtt_min while MB/s scales 5x).
                    if self.startup_eval_ticks >= STARTUP_MIN_EVAL_TICKS
                        && prev_peak_bps > 0.0
                        && current_bps < prev_peak_bps * PLATEAU_RATIO
                    {
                        self.plateau_ticks = self.plateau_ticks.saturating_add(1);
                    } else {
                        self.plateau_ticks = 0;
                    }

                    if self.plateau_ticks >= PLATEAU_CONSECUTIVE_WINDOWS {
                        self.enter_cruise(now);
                    } else {
                        let throughput_rising = current_bps > 0.0
                            && (self.startup_eval_ticks < STARTUP_MIN_EVAL_TICKS
                                || current_bps >= prev_peak_bps * STARTUP_RISING_RATIO);
                        if throughput_rising && !self.is_in_cooldown_at(now) {
                            let step = (self.window / 4).max(8);
                            self.window = (self.window + step).min(self.config.max_concurrency);
                        }
                        self.startup_eval_ticks = self.startup_eval_ticks.saturating_add(1);
                    }
                }
                AimdPhase::Cruise => {
                    if self.cruise_probe_active {
                        self.cruise_probe_active = false;
                        self.last_cruise_probe_at = now;
                        if prev_peak_bps > 0.0
                            && current_bps > prev_peak_bps * CRUISE_PROBE_BREAKOUT_RATIO
                        {
                            // Genuine headroom opened up: re-enter Startup to ramp multiplicatively.
                            self.phase = AimdPhase::Startup;
                            self.plateau_ticks = 0;
                            self.startup_eval_ticks = 0;
                            self.pre_probe_window = self.window;
                        } else if current_bps > prev_peak_bps {
                            // Modest gain: keep the expanded Cruise window.
                            self.pre_probe_window = self.window;
                        } else {
                            // Unproductive probe: revert cleanly without shrinking below best_window_for_peak.
                            let floor = self
                                .pre_probe_window
                                .max(self.best_window_for_peak)
                                .clamp(self.config.min_concurrency, self.config.max_concurrency);
                            self.window = floor;
                        }
                    } else if !self.is_in_cooldown_at(now)
                        && current_bps > 0.0
                        && now.saturating_duration_since(self.last_cruise_probe_at)
                            >= CRUISE_PROBE_INTERVAL
                    {
                        self.pre_probe_window = self.window;
                        let probe_step = (self.window / 4).max(12);
                        self.window = (self.window + probe_step).min(self.config.max_concurrency);
                        self.cruise_probe_active = true;
                        self.last_cruise_probe_at = now;
                    }
                }
            }

            self.prev_bytes_per_sec = current_bps;
            self.bytes_per_sec = current_bps;
            self.window_bytes = 0;
            self.window_requests = 0;
            self.window_started_at = now;
        }
    }

    fn compute_bdp_window(&self) -> Option<usize> {
        if self.peak_rps <= 0.0 || self.rtt_min_ms <= 0.0 {
            return None;
        }
        let bdp = self.peak_rps * (self.rtt_min_ms / 1000.0) * BDP_HEADROOM_FACTOR;
        if !bdp.is_finite() || bdp <= 0.0 {
            return None;
        }
        let clamped =
            (bdp.ceil() as usize).clamp(self.config.min_concurrency, self.config.max_concurrency);
        Some(clamped)
    }

    fn enter_cruise(&mut self, now: Instant) {
        self.phase = AimdPhase::Cruise;
        self.plateau_ticks = 0;
        self.cruise_probe_active = false;
        self.last_cruise_probe_at = now;
        let bdp_w = self
            .compute_bdp_window()
            .unwrap_or(self.best_window_for_peak);
        self.window = self
            .best_window_for_peak
            .max(bdp_w)
            .clamp(self.config.min_concurrency, self.config.max_concurrency);
        self.pre_probe_window = self.window;
    }

    /// Records an HTTP `404 Not Found` response.
    ///
    /// Applies **zero** concurrency window penalty, zero cooldown, and does not disturb `rtt_min_ms`.
    pub fn on_not_found(&mut self, _rtt_ms: f64) {
        self.on_not_found_at(Instant::now(), _rtt_ms);
    }

    pub fn on_not_found_at(&mut self, _now: Instant, _rtt_ms: f64) {
        self.inflight = self.inflight.saturating_sub(1);
        self.total_requests += 1;
        self.not_found_events += 1;
        self.consecutive_throttles = 0;
        self.consecutive_network_errors = 0;
    }

    /// Records a hard or soft throttling event (`429`, `403`, `503`, `3xx` block redirect, or HTML soft-block).
    ///
    /// Halves the concurrency window (`max(min, W/2)`), schedules a jittered exponential cooldown,
    /// and trips the circuit breaker after `circuit_breaker_threshold` consecutive throttles.
    pub fn on_throttle(&mut self) {
        self.on_throttle_at(Instant::now());
    }

    pub fn on_throttle_at(&mut self, now: Instant) {
        self.inflight = self.inflight.saturating_sub(1);
        self.total_requests += 1;
        self.throttle_events += 1;
        self.consecutive_throttles = self.consecutive_throttles.saturating_add(1);
        self.error_penalty =
            (self.error_penalty * ERROR_PENALTY_THROTTLE_MULT).min(ERROR_PENALTY_MAX);

        // Immediately exit Startup on any throttling signal.
        self.phase = AimdPhase::Cruise;
        self.plateau_ticks = 0;
        self.cruise_probe_active = false;
        self.last_cruise_probe_at = now;

        // Multiplicative decrease: W = max(min, W / 2).
        self.window = (self.window / 2).max(self.config.min_concurrency);
        self.best_window_for_peak = self.window;
        self.pre_probe_window = self.window;

        // Reset throughput baseline so post-cooldown probing starts clean.
        self.prev_bytes_per_sec = 0.0;
        self.peak_bytes_per_sec = 0.0;
        self.peak_rps = 0.0;
        self.window_bytes = 0;
        self.window_requests = 0;
        self.window_started_at = now;

        // Exponential backoff with +/-25% jitter.
        let exp = (self.consecutive_throttles - 1).min(6);
        let raw_ms = self
            .config
            .base_cooldown_ms
            .saturating_mul(1u64 << exp)
            .min(self.config.max_cooldown_ms);
        let jitter_factor = 0.75 + 0.50 * self.next_unit_f64();
        let cooldown_ms = ((raw_ms as f64) * jitter_factor).round().max(1.0) as u64;
        self.cooldown_until = Some(now + Duration::from_millis(cooldown_ms));

        if self.consecutive_throttles >= self.config.circuit_breaker_threshold {
            self.circuit_open_until =
                Some(now + Duration::from_millis(self.config.circuit_open_ms));
        }
    }

    /// Records a transport reset on a recycled/idle HTTP/2 connection (`GOAWAY`, reset, broken pipe).
    ///
    /// A single isolated idle reset (`consecutive_network_errors == 1`) does **not** slash `window`
    /// or trigger a global cooldown pause; once consecutive errors reach `>= 2`, normal backoff and
    /// circuit-breaking apply.
    pub fn on_idle_connection_reset(&mut self) {
        self.on_idle_connection_reset_at(Instant::now());
    }

    pub fn on_idle_connection_reset_at(&mut self, now: Instant) {
        self.inflight = self.inflight.saturating_sub(1);
        self.total_requests += 1;
        self.network_error_events += 1;
        self.consecutive_network_errors = self.consecutive_network_errors.saturating_add(1);

        if self.consecutive_network_errors < 2 {
            // Isolated idle H2 reset: client has already been rebuilt; preserve concurrency window.
            return;
        }

        self.apply_network_backoff_at(now);
    }

    /// Records a transient transport/network error (timeout, connect failure, 5xx).
    pub fn on_network_error(&mut self) {
        self.on_network_error_at(Instant::now());
    }

    pub fn on_network_error_at(&mut self, now: Instant) {
        self.inflight = self.inflight.saturating_sub(1);
        self.total_requests += 1;
        self.network_error_events += 1;
        self.consecutive_network_errors = self.consecutive_network_errors.saturating_add(1);
        self.apply_network_backoff_at(now);
    }

    fn apply_network_backoff_at(&mut self, now: Instant) {
        self.error_penalty =
            (self.error_penalty * ERROR_PENALTY_NETERR_MULT).min(ERROR_PENALTY_MAX);

        // Gentle backoff so we don't thrash a flaky proxy while avoiding over-penalizing transient blips.
        let reduced = ((self.window as f64) * 0.75).floor() as usize;
        self.window = reduced.max(self.config.min_concurrency);
        self.best_window_for_peak = self.best_window_for_peak.min(self.window);
        self.cruise_probe_active = false;
        self.pre_probe_window = self.window;
        self.last_cruise_probe_at = now;

        let short_ms = (250u64.saturating_mul(self.consecutive_network_errors.min(8) as u64))
            .min(self.config.max_cooldown_ms);
        let candidate = now + Duration::from_millis(short_ms);
        self.cooldown_until = Some(
            self.cooldown_until
                .map_or(candidate, |existing| existing.max(candidate)),
        );

        // If an egress proxy is completely dead, trip its circuit breaker so peers absorb traffic.
        let dead_threshold = self
            .config
            .circuit_breaker_threshold
            .saturating_mul(2)
            .max(8);
        if self.consecutive_network_errors >= dead_threshold {
            self.circuit_open_until =
                Some(now + Duration::from_millis(self.config.circuit_open_ms / 2));
        }
    }

    pub fn snapshot(&self) -> EgressMetrics {
        self.snapshot_at(Instant::now())
    }

    pub fn snapshot_at(&self, now: Instant) -> EgressMetrics {
        EgressMetrics {
            name: self.name.clone(),
            window: self.window,
            inflight: self.inflight,
            available_permits: self.available_permits_at(now),
            rtt_min_ms: self.rtt_min_ms,
            rtt_ewma_ms: self.rtt_ewma_ms,
            bytes_per_sec: self.bytes_per_sec,
            goodput_bps: self.goodput_bps,
            error_penalty: self.error_penalty,
            peak_bytes_per_sec: self.peak_bytes_per_sec,
            phase: self.phase,
            consecutive_throttles: self.consecutive_throttles,
            in_cooldown: self.is_in_cooldown_at(now),
            circuit_open: self.is_circuit_open_at(now),
            total_requests: self.total_requests,
            throttle_events: self.throttle_events,
            not_found_events: self.not_found_events,
            network_error_events: self.network_error_events,
            total_bytes: self.total_bytes,
        }
    }

    fn next_unit_f64(&mut self) -> f64 {
        // xorshift64*
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        let v = x.wrapping_mul(0x2545_f491_4f6c_dd1d);
        // Map top 53 bits to [0.0, 1.0)
        ((v >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}
