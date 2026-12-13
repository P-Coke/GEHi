use super::EgressPool;
use super::slot::{SlotPermitGuard, try_acquire_hedge_permit};
use crate::egress::FetchOutcome;
use crate::egress::allowlist::validate_google_url;
use crate::egress::redact::{
    is_html_soft_block, resolve_safe_wayback_redirect, sanitize_error_text, should_rebuild_client,
};
use crate::error::{GehiError, Result};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use wreq::StatusCode;

const HEDGE_DELAY_MULTIPLIER: f64 = 2.2;
const HEDGE_DELAY_MIN_MS: f64 = 250.0;
const HEDGE_DELAY_MAX_MS: f64 = 1500.0;
const FAST_SLOT_RTT_RATIO: f64 = 1.5;
const GOODPUT_MIN_FLOOR_BPS: f64 = 1_024.0;
const COLD_START_GOODPUT_BPS: f64 = 64.0 * 1024.0;
const COLD_START_RTT_MS: f64 = 100.0;
/// 5% low-frequency recovery probing: every 20th multi-candidate routing pick probes a lower-scored healthy slot.
const RECOVERY_PROBE_INTERVAL: u64 = 20;

enum SlotAttemptOutcome {
    Done(FetchOutcome),
    RetryableError(GehiError),
    FatalError(GehiError),
}

impl EgressPool {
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
                if should_rebuild_client(&err) && !err.is_timeout() {
                    slot.rebuild_client(client_idx, client_gen);
                    guard.finish_idle_reset();
                } else {
                    if should_rebuild_client(&err) {
                        slot.rebuild_client(client_idx, client_gen);
                    }
                    guard.finish_network_error();
                }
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
                if should_rebuild_client(&err) && !err.is_timeout() {
                    slot.rebuild_client(client_idx, client_gen);
                    guard.finish_idle_reset();
                } else {
                    if should_rebuild_client(&err) {
                        slot.rebuild_client(client_idx, client_gen);
                    }
                    guard.finish_network_error();
                }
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
