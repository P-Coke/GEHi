//! Viewport center tracker and cancellation-safe min-heap [`PriorityGate`] for
//! center-first interactive XYZ tile scheduling.

use arc_swap::ArcSwap;
use gehi_core::raster::xyz_tile_bounds;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// Default concurrent L1-miss tile renders admitted through [`PriorityGate`].
///
/// With `tile_size=512`, each admitted miss fetches 2–6 Keyhole tiles concurrently, so 8–12
/// live slots readily saturate 32–64+ upstream HTTP/2 streams while preserving strict
/// center-first ordering under burst load.
pub const DEFAULT_PRIORITY_GATE_SLOTS: usize = 8;

/// Reported active client viewport center & generation counter.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ViewportHint {
    pub center_lon: f64,
    pub center_lat: f64,
    pub zoom: u8,
    #[serde(rename = "gen")]
    pub generation: u64,
}

/// Lock-free atomic store for the most recently reported client viewport.
pub struct ViewportTracker {
    current: ArcSwap<Option<ViewportHint>>,
    auto_gen: AtomicU64,
}

impl Default for ViewportTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewportTracker {
    pub fn new() -> Self {
        Self {
            current: ArcSwap::from_pointee(None),
            auto_gen: AtomicU64::new(0),
        }
    }

    /// Updates the active viewport hint; monotonically increments `generation` if omitted.
    pub fn update(
        &self,
        center_lon: f64,
        center_lat: f64,
        zoom: u8,
        generation: Option<u64>,
    ) -> ViewportHint {
        let effective_gen = match generation {
            Some(g) => {
                self.auto_gen.fetch_max(g, Ordering::Relaxed);
                g
            }
            None => self.auto_gen.fetch_add(1, Ordering::Relaxed) + 1,
        };
        let hint = ViewportHint {
            center_lon,
            center_lat,
            zoom,
            generation: effective_gen,
        };
        self.current.store(Arc::new(Some(hint)));
        hint
    }

    /// Returns the currently stored viewport hint, or `None` if no viewport has been reported.
    #[inline]
    pub fn get(&self) -> Option<ViewportHint> {
        **self.current.load()
    }

    /// Computes a quantized center-distance priority key (`d^2`, smaller = higher priority) for
    /// XYZ tile `(z, x, y)`. Returns `None` when no viewport hint has been reported so callers
    /// degrade to zero-overhead direct execution.
    pub fn tile_priority_key(&self, z: u8, x: u32, y: u32) -> Option<u64> {
        let vp = self.get()?;
        let bounds = xyz_tile_bounds(z, x, y).ok()?;
        let tile_lon = 0.5 * (bounds.west + bounds.east);
        let tile_lat = 0.5 * (bounds.south + bounds.north);
        let d2 = isotropic_deg_d2(tile_lon, tile_lat, vp.center_lon, vp.center_lat);
        // Scale d^2 into integer microseconds-like units; add zoom-mismatch tier so current-zoom
        // tiles beat stale-zoom requests during rapid zooming.
        let zoom_diff = u64::from(z.abs_diff(vp.zoom));
        let dist_units = (d2 * 1_000_000.0).min(1e15) as u64;
        Some(
            zoom_diff
                .saturating_mul(1_000_000_000_000)
                .saturating_add(dist_units),
        )
    }
}

/// Latitude-corrected squared angular distance (`dlon_scaled^2 + dlat^2`) in degrees².
#[inline]
pub fn isotropic_deg_d2(lon: f64, lat: f64, center_lon: f64, center_lat: f64) -> f64 {
    let mut dlon = (lon - center_lon).abs();
    if dlon > 180.0 {
        dlon = 360.0 - dlon;
    }
    let cos_lat = center_lat.to_radians().cos().abs().max(0.1);
    let dx = dlon * cos_lat;
    let dy = lat - center_lat;
    dx * dx + dy * dy
}

struct WaitEntry {
    priority: u64,
    seq: u64,
    tx: oneshot::Sender<PriorityPermit>,
}

impl PartialEq for WaitEntry {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}

impl Eq for WaitEntry {}

impl PartialOrd for WaitEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WaitEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct GateInner {
    in_flight: usize,
    seq: u64,
    waiters: BinaryHeap<Reverse<WaitEntry>>,
}

/// Cancellation-safe min-heap concurrency gate releasing waiters strictly in ascending
/// priority order (smallest `d^2` = closest to viewport center first).
pub struct PriorityGate {
    max_concurrent: usize,
    inner: Mutex<GateInner>,
    queued_count: AtomicUsize,
    active_count: AtomicUsize,
}

/// RAII permit automatically releasing its slot (or handing it directly to the highest-priority
/// waiting task) when dropped — guaranteed leak-free under arbitrary async cancellation.
pub struct PriorityPermit {
    gate: Arc<PriorityGate>,
    armed: bool,
}

impl Drop for PriorityPermit {
    fn drop(&mut self) {
        if self.armed {
            self.gate.release_one();
        }
    }
}

impl PriorityGate {
    pub fn new(max_concurrent: usize) -> Arc<Self> {
        Arc::new(Self {
            max_concurrent: max_concurrent.max(1),
            inner: Mutex::new(GateInner {
                in_flight: 0,
                seq: 0,
                waiters: BinaryHeap::new(),
            }),
            queued_count: AtomicUsize::new(0),
            active_count: AtomicUsize::new(0),
        })
    }

    /// Acquires a permit ordered by ascending `priority` (smaller value = admitted sooner).
    pub async fn acquire(self: &Arc<Self>, priority: u64) -> PriorityPermit {
        let rx_opt = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if guard.in_flight < self.max_concurrent && guard.waiters.is_empty() {
                guard.in_flight += 1;
                self.active_count.store(guard.in_flight, Ordering::Relaxed);
                None
            } else {
                guard.seq = guard.seq.wrapping_add(1);
                let seq = guard.seq;
                let (tx, rx) = oneshot::channel();
                guard.waiters.push(Reverse(WaitEntry { priority, seq, tx }));
                self.queued_count
                    .store(guard.waiters.len(), Ordering::Relaxed);
                Some(rx)
            }
        };

        match rx_opt {
            None => PriorityPermit {
                gate: Arc::clone(self),
                armed: true,
            },
            Some(rx) => match rx.await {
                Ok(permit) => permit,
                // Sender is only dropped if the gate itself were torn down; fall back gracefully.
                Err(_) => PriorityPermit {
                    gate: Arc::clone(self),
                    armed: false,
                },
            },
        }
    }

    fn release_one(self: &Arc<Self>) {
        loop {
            let next_tx = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                match guard.waiters.pop() {
                    Some(Reverse(entry)) => {
                        self.queued_count
                            .store(guard.waiters.len(), Ordering::Relaxed);
                        Some(entry.tx)
                    }
                    None => {
                        guard.in_flight = guard.in_flight.saturating_sub(1);
                        self.active_count.store(guard.in_flight, Ordering::Relaxed);
                        self.queued_count.store(0, Ordering::Relaxed);
                        None
                    }
                }
            };

            let Some(tx) = next_tx else {
                return;
            };

            // Transfer permit directly to the waiting task. If the waiter already cancelled,
            // `tx.send` returns `Err(permit)`; suppress recursive drop by forgetting nothing —
            // instead check `tx.is_closed()` before constructing the permit!
            if tx.is_closed() {
                continue;
            }
            let permit = PriorityPermit {
                gate: Arc::clone(self),
                armed: true,
            };
            match tx.send(permit) {
                Ok(()) => return,
                Err(mut returned_permit) => {
                    // Disarm before drop to prevent recursive release_one while properly dropping the Arc.
                    returned_permit.armed = false;
                    drop(returned_permit);
                    continue;
                }
            }
        }
    }

    /// Returns `true` if live high-priority tile requests are actively queued or running.
    #[inline]
    pub fn has_live_pressure(&self) -> bool {
        self.queued_count.load(Ordering::Relaxed) > 0
            || self.active_count.load(Ordering::Relaxed) >= self.max_concurrent / 2
    }

    #[inline]
    pub fn active(&self) -> usize {
        self.active_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn queued(&self) -> usize {
        self.queued_count.load(Ordering::Relaxed)
    }
}
