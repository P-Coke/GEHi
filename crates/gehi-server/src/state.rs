use crate::priority::{DEFAULT_PRIORITY_GATE_SLOTS, PriorityGate, ViewportTracker};
use arc_swap::ArcSwap;
use bytes::Bytes;
use dashmap::DashMap;
use gehi_core::provider::WaybackClient;
use gehi_core::{
    DateMatchPolicy, EngineConfig, GehiEngine, ProgressEvent, Result, XyzOutputFormat,
};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, Semaphore, broadcast};

/// Concurrency amplifier for background `/api/prefetch` tile warm-up (24 concurrent tile jobs
/// × 2–4 Keyhole tiles each easily drives 64+ parallel upstream HTTP/2 streams without stalling
/// live requests).
const PREFETCH_MAX_CONCURRENCY: usize = 24;
const JOB_EVENT_CHANNEL_CAPACITY: usize = 256;
/// Maximum number of completed/failed/cancelled jobs retained in memory by [`JobManager`].
pub const MAX_RETAINED_FINISHED_JOBS: usize = 128;
/// Time-to-live (seconds) for finished jobs retained in memory by [`JobManager`].
pub const FINISHED_JOB_TTL_SECS: u64 = 1800;

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Source selector accepted on `/tiles/{source}/...` and metadata endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileSource {
    Google,
    GoogleDefault,
    Wayback,
}

impl TileSource {
    pub fn parse_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "google" | "ge" | "google_earth" => Ok(Self::Google),
            "google_default" | "default" | "ge_default" => Ok(Self::GoogleDefault),
            "wayback" | "esri" | "esri_wayback" => Ok(Self::Wayback),
            other => Err(gehi_core::GehiError::invalid_input(format!(
                "Unknown tile source '{other}'; expected one of: google, google_default, wayback"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::GoogleDefault => "google_default",
            Self::Wayback => "wayback",
        }
    }
}

/// Cache key for the rendered XYZ tile L1 `moka` Single-Flight cache.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RenderedTileKey {
    pub source: TileSource,
    pub date_spec: String,
    pub policy_tag: u8,
    pub fallback_levels: u8,
    pub max_date_diff_days: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: i8,
    pub allow_default_layer_fallback: bool,
    pub providers_key: String,
    pub z: u8,
    pub x: u32,
    pub y: u32,
    pub tile_size: u32,
    pub format: XyzOutputFormat,
    pub quality: u8,
}

impl RenderedTileKey {
    pub const fn policy_to_tag(policy: DateMatchPolicy) -> u8 {
        match policy {
            DateMatchPolicy::Exact => 0,
            DateMatchPolicy::OnOrBefore => 1,
            DateMatchPolicy::Closest => 2,
            DateMatchPolicy::OnOrAfter => 3,
        }
    }
}

/// Cached rendered (or zero-decode passthrough) XYZ tile response stored in L1 RAM.
#[derive(Debug, Clone)]
pub struct CachedTilePayload {
    pub bytes: Bytes,
    pub content_type: &'static str,
    pub actual_dates_header: String,
    pub source_tiles: usize,
    pub min_got_level: Option<u8>,
    pub max_got_level: Option<u8>,
    pub used_default_layer: bool,
    pub has_transparency: bool,
}

/// Live atomic-swappable engine pair + rendered XYZ Single-Flight L1 cache.
pub struct RuntimeEngines {
    pub engine: Arc<GehiEngine>,
    pub wayback: Arc<WaybackClient>,
    pub config: EngineConfig,
    pub rendered_cache: Cache<RenderedTileKey, Arc<CachedTilePayload>>,
    pub dbroot_ready: AtomicBool,
    pub wayback_ready: AtomicBool,
}

impl RuntimeEngines {
    pub fn build(
        engine_config: EngineConfig,
        l1_rendered_mb: u64,
        wayback_config_url: Option<&str>,
        wayback_tilemap_base_url: Option<&str>,
    ) -> Result<Self> {
        let engine = Arc::new(GehiEngine::new(engine_config.clone())?);
        let egress = engine.egress_pool();
        let cache = engine.cache_manager();
        let wayback = match (wayback_config_url, wayback_tilemap_base_url) {
            (Some(cfg_url), Some(tm_url)) => Arc::new(WaybackClient::with_base_urls(
                egress,
                cache,
                cfg_url.to_owned(),
                tm_url.to_owned(),
            )),
            (Some(cfg_url), None) => Arc::new(WaybackClient::with_base_urls(
                egress,
                cache,
                cfg_url.to_owned(),
                gehi_core::provider::WAYBACK_TILEMAP_BASE_URL.to_owned(),
            )),
            _ => Arc::new(WaybackClient::new(egress, cache)),
        };

        let rendered_bytes = l1_rendered_mb.max(8).saturating_mul(1024 * 1024);
        let rendered_cache = Cache::builder()
            .max_capacity(rendered_bytes)
            .weigher(|_k: &RenderedTileKey, v: &Arc<CachedTilePayload>| {
                (v.bytes.len().saturating_add(128)).min(u32::MAX as usize) as u32
            })
            .build();

        Ok(Self {
            engine,
            wayback,
            config: engine_config,
            rendered_cache,
            dbroot_ready: AtomicBool::new(false),
            wayback_ready: AtomicBool::new(false),
        })
    }

    /// Spawns background pre-warming of `dbRoot.v5` and Esri Wayback `waybackconfig.json`.
    pub fn spawn_prewarm(self: &Arc<Self>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let db_fut = async {
                if this.engine.prewarm().await.is_ok() {
                    this.dbroot_ready.store(true, Ordering::Relaxed);
                }
            };
            let wb_fut = async {
                if this.wayback.fetch_releases(false).await.is_ok() {
                    this.wayback_ready.store(true, Ordering::Relaxed);
                }
            };
            tokio::join!(db_fut, wb_fut);
        });
    }
}

/// Cumulative server-level performance counters.
#[derive(Debug, Default)]
pub struct ServerMetrics {
    pub tile_requests: AtomicU64,
    pub tile_l1_hits: AtomicU64,
    pub tile_l1_misses: AtomicU64,
    pub wayback_passthrough_tiles: AtomicU64,
    pub prefetch_tiles_warmed: AtomicU64,
    pub api_requests: AtomicU64,
    pub total_render_us: AtomicU64,
    pub render_samples: AtomicU64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerMetricsSnapshot {
    pub tile_requests: u64,
    pub tile_l1_hits: u64,
    pub tile_l1_misses: u64,
    pub tile_l1_hit_ratio: f64,
    pub wayback_passthrough_tiles: u64,
    pub prefetch_tiles_warmed: u64,
    pub api_requests: u64,
    pub avg_render_ms: f64,
    pub rendered_l1_entries: u64,
    pub rendered_l1_bytes: u64,
    pub decoded_l1_entries: u64,
    pub decoded_l1_bytes: u64,
}

impl ServerMetrics {
    pub fn record_render_us(&self, elapsed_us: u64) {
        self.total_render_us
            .fetch_add(elapsed_us, Ordering::Relaxed);
        self.render_samples.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self, runtime: &RuntimeEngines) -> ServerMetricsSnapshot {
        let tile_requests = self.tile_requests.load(Ordering::Relaxed);
        let tile_l1_hits = self.tile_l1_hits.load(Ordering::Relaxed);
        let tile_l1_misses = self.tile_l1_misses.load(Ordering::Relaxed);
        let total_lookups = tile_l1_hits + tile_l1_misses;
        let tile_l1_hit_ratio = if total_lookups == 0 {
            0.0
        } else {
            tile_l1_hits as f64 / total_lookups as f64
        };
        let samples = self.render_samples.load(Ordering::Relaxed);
        let total_us = self.total_render_us.load(Ordering::Relaxed);
        let avg_render_ms = if samples == 0 {
            0.0
        } else {
            (total_us as f64 / samples as f64) / 1000.0
        };
        let (decoded_l1_entries, decoded_l1_bytes) = runtime.engine.decoded_tile_cache_stats();

        ServerMetricsSnapshot {
            tile_requests,
            tile_l1_hits,
            tile_l1_misses,
            tile_l1_hit_ratio,
            wayback_passthrough_tiles: self.wayback_passthrough_tiles.load(Ordering::Relaxed),
            prefetch_tiles_warmed: self.prefetch_tiles_warmed.load(Ordering::Relaxed),
            api_requests: self.api_requests.load(Ordering::Relaxed),
            avg_render_ms,
            rendered_l1_entries: runtime.rendered_cache.entry_count(),
            rendered_l1_bytes: runtime.rendered_cache.weighted_size(),
            decoded_l1_entries,
            decoded_l1_bytes,
        }
    }
}

/// Lifecycle state of an asynchronous server-managed job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Event emitted on `GET /api/jobs/{id}/events` (SSE).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JobSseEvent {
    Progress { progress: ProgressEvent },
    Completed { result: serde_json::Value },
    Failed { error: String, code: String },
    Cancelled { message: String },
}

/// Snapshot returned by `GET /api/jobs/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub id: String,
    pub kind: String,
    pub status: JobStatus,
    pub created_at_unix: u64,
    pub last_progress: Option<ProgressEvent>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
}

pub struct JobRecord {
    pub id: String,
    pub kind: String,
    pub created_at_unix: u64,
    pub finished_at_unix: AtomicU64,
    pub status: Mutex<JobStatus>,
    pub cancel: Arc<AtomicBool>,
    pub cancel_notify: Arc<Notify>,
    pub last_progress: Mutex<Option<ProgressEvent>>,
    pub result: Mutex<Option<serde_json::Value>>,
    pub error: Mutex<Option<String>>,
    pub tx: broadcast::Sender<JobSseEvent>,
}

impl JobRecord {
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    pub fn snapshot(&self) -> JobSnapshot {
        JobSnapshot {
            id: self.id.clone(),
            kind: self.kind.clone(),
            status: *self.status.lock().unwrap_or_else(|p| p.into_inner()),
            created_at_unix: self.created_at_unix,
            last_progress: self
                .last_progress
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            result: self
                .result
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            error: self.error.lock().unwrap_or_else(|p| p.into_inner()).clone(),
        }
    }

    pub fn emit_progress(&self, ev: ProgressEvent) {
        *self.last_progress.lock().unwrap_or_else(|p| p.into_inner()) = Some(ev.clone());
        let _ = self.tx.send(JobSseEvent::Progress { progress: ev });
    }

    pub fn finish_ok(&self, val: serde_json::Value) {
        *self.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(val.clone());
        *self.status.lock().unwrap_or_else(|p| p.into_inner()) = JobStatus::Completed;
        self.finished_at_unix
            .store(unix_now_secs(), Ordering::Relaxed);
        let _ = self.tx.send(JobSseEvent::Completed { result: val });
    }

    pub fn finish_err(&self, err: &gehi_core::GehiError) {
        self.finished_at_unix
            .store(unix_now_secs(), Ordering::Relaxed);
        if err.code == gehi_core::ErrorCode::Cancelled {
            *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(err.message.clone());
            *self.status.lock().unwrap_or_else(|p| p.into_inner()) = JobStatus::Cancelled;
            let _ = self.tx.send(JobSseEvent::Cancelled {
                message: err.message.clone(),
            });
        } else {
            *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(err.message.clone());
            *self.status.lock().unwrap_or_else(|p| p.into_inner()) = JobStatus::Failed;
            let _ = self.tx.send(JobSseEvent::Failed {
                error: err.message.clone(),
                code: err.code.as_str().to_owned(),
            });
        }
    }
}

/// Tracks active and recent background download/catalog/batch jobs with bounded retention
/// for finished jobs so long-lived `gehi serve` processes never leak memory.
pub struct JobManager {
    next_seq: AtomicU64,
    jobs: DashMap<String, Arc<JobRecord>>,
    max_retained_finished: usize,
    finished_ttl_secs: u64,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::with_limits(MAX_RETAINED_FINISHED_JOBS, FINISHED_JOB_TTL_SECS)
    }
}

impl JobManager {
    pub fn with_limits(max_retained_finished: usize, finished_ttl_secs: u64) -> Self {
        Self {
            next_seq: AtomicU64::new(0),
            jobs: DashMap::new(),
            max_retained_finished,
            finished_ttl_secs,
        }
    }

    pub fn create(&self, kind: impl Into<String>) -> Arc<JobRecord> {
        self.prune_finished();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now = unix_now_secs();
        let id = format!("job-{now}-{seq}");
        let (tx, _) = broadcast::channel(JOB_EVENT_CHANNEL_CAPACITY);
        let rec = Arc::new(JobRecord {
            id: id.clone(),
            kind: kind.into(),
            created_at_unix: now,
            finished_at_unix: AtomicU64::new(0),
            status: Mutex::new(JobStatus::Running),
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            last_progress: Mutex::new(None),
            result: Mutex::new(None),
            error: Mutex::new(None),
            tx,
        });
        self.jobs.insert(id, Arc::clone(&rec));
        rec
    }

    pub fn get(&self, id: &str) -> Option<Arc<JobRecord>> {
        self.jobs.get(id).map(|r| Arc::clone(r.value()))
    }

    pub fn list(&self) -> Vec<JobSnapshot> {
        self.prune_finished();
        self.jobs.iter().map(|r| r.value().snapshot()).collect()
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Evicts expired or excess finished jobs while never evicting running jobs.
    pub fn prune_finished(&self) {
        self.prune_finished_at(unix_now_secs());
    }

    /// Deterministic eviction helper for tests and [`Self::prune_finished`].
    pub fn prune_finished_at(&self, now_secs: u64) {
        let mut finished: Vec<(String, u64, u64)> = Vec::new();
        for entry in self.jobs.iter() {
            let rec = entry.value();
            let status = *rec.status.lock().unwrap_or_else(|p| p.into_inner());
            if status != JobStatus::Running {
                let fin = rec.finished_at_unix.load(Ordering::Relaxed);
                finished.push((entry.key().clone(), fin, rec.created_at_unix));
            }
        }
        if finished.is_empty() {
            return;
        }

        let mut retained = Vec::with_capacity(finished.len());
        for (id, fin, created) in finished {
            if fin > 0 && now_secs.saturating_sub(fin) > self.finished_ttl_secs {
                self.jobs.remove(&id);
            } else {
                retained.push((id, fin, created));
            }
        }

        if retained.len() > self.max_retained_finished {
            retained.sort_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| a.0.cmp(&b.0))
            });
            let excess = retained.len() - self.max_retained_finished;
            for (id, _, _) in retained.into_iter().take(excess) {
                self.jobs.remove(&id);
            }
        }
    }
}

/// Shared application state injected into every `axum` handler.
pub struct ServerState {
    pub bound_origin: String,
    pub engines: ArcSwap<RuntimeEngines>,
    pub auth_token: Option<String>,
    pub default_jpeg_quality: u8,
    pub l1_rendered_mb: u64,
    pub wayback_config_url: Option<String>,
    pub wayback_tilemap_base_url: Option<String>,
    pub prewarm: bool,
    pub started_at: Instant,
    pub viewport: Arc<ViewportTracker>,
    pub priority_gate: Arc<PriorityGate>,
    pub prefetch_sem: Arc<Semaphore>,
    active_prefetch_cancel: Mutex<Option<Arc<AtomicBool>>>,
    pub metrics: Arc<ServerMetrics>,
    pub jobs: Arc<JobManager>,
}

impl ServerState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bound_origin: String,
        engine_config: EngineConfig,
        auth_token: Option<String>,
        default_jpeg_quality: u8,
        l1_rendered_mb: u64,
        wayback_config_url: Option<String>,
        wayback_tilemap_base_url: Option<String>,
        prewarm: bool,
    ) -> Result<Self> {
        let runtime = Arc::new(RuntimeEngines::build(
            engine_config,
            l1_rendered_mb,
            wayback_config_url.as_deref(),
            wayback_tilemap_base_url.as_deref(),
        )?);
        if prewarm {
            runtime.spawn_prewarm();
        }
        Ok(Self {
            bound_origin,
            engines: ArcSwap::new(runtime),
            auth_token,
            default_jpeg_quality: default_jpeg_quality.clamp(40, 100),
            l1_rendered_mb,
            wayback_config_url,
            wayback_tilemap_base_url,
            prewarm,
            started_at: Instant::now(),
            viewport: Arc::new(ViewportTracker::new()),
            priority_gate: PriorityGate::new(DEFAULT_PRIORITY_GATE_SLOTS),
            prefetch_sem: Arc::new(Semaphore::new(PREFETCH_MAX_CONCURRENCY)),
            active_prefetch_cancel: Mutex::new(None),
            metrics: Arc::new(ServerMetrics::default()),
            jobs: Arc::new(JobManager::default()),
        })
    }

    /// Cancels any currently running background `/api/prefetch` task.
    pub fn cancel_active_prefetch(&self) {
        let mut guard = self
            .active_prefetch_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = guard.take() {
            prev.store(true, Ordering::SeqCst);
        }
    }

    /// Cancels any previous prefetch task, installs a fresh cancellation flag, and returns
    /// `(cancel_flag, current_viewport_generation)`.
    pub fn begin_prefetch_generation(&self) -> (Arc<AtomicBool>, Option<u64>) {
        let fresh = Arc::new(AtomicBool::new(false));
        let mut guard = self
            .active_prefetch_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = guard.replace(Arc::clone(&fresh)) {
            prev.store(true, Ordering::SeqCst);
        }
        (fresh, self.viewport.get().map(|v| v.generation))
    }

    /// Lock-free read of the current active engines + rendered tile cache.
    #[inline]
    pub fn runtime(&self) -> Arc<RuntimeEngines> {
        self.engines.load_full()
    }

    /// Atomically swaps in a freshly configured `RuntimeEngines` (e.g. after proxy/cache hot-reload).
    pub async fn rebuild_engines(&self, new_cfg: EngineConfig) -> Result<()> {
        let prev = self.runtime();
        let _ = prev.engine.flush().await;
        let fresh = Arc::new(RuntimeEngines::build(
            new_cfg,
            self.l1_rendered_mb,
            self.wayback_config_url.as_deref(),
            self.wayback_tilemap_base_url.as_deref(),
        )?);
        if self.prewarm {
            fresh.spawn_prewarm();
        }
        self.engines.store(fresh);
        Ok(())
    }

    /// Flushes persistent SQLite/BBR warm-start state prior to graceful shutdown.
    pub async fn flush(&self) -> Result<()> {
        self.runtime().engine.flush().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_manager_prunes_excess_and_expired_finished_jobs_but_keeps_running() {
        let mgr = JobManager::with_limits(2, 60);
        let running = mgr.create("download");
        let j1 = mgr.create("download");
        let j2 = mgr.create("download");
        let j3 = mgr.create("download");

        j1.finish_ok(serde_json::json!({"n": 1}));
        j1.finished_at_unix.store(100, Ordering::Relaxed);
        j2.finish_ok(serde_json::json!({"n": 2}));
        j2.finished_at_unix.store(110, Ordering::Relaxed);
        j3.finish_ok(serde_json::json!({"n": 3}));
        j3.finished_at_unix.store(120, Ordering::Relaxed);

        // Max retained finished = 2 -> j1 (oldest) is evicted; running + j2 + j3 remain.
        mgr.prune_finished_at(130);
        assert!(mgr.get(&running.id).is_some());
        assert!(mgr.get(&j1.id).is_none());
        assert!(mgr.get(&j2.id).is_some());
        assert!(mgr.get(&j3.id).is_some());

        // TTL expiry (60s): at t=175, j2 (110, age 65 > 60) is evicted; j3 (120, age 55 <= 60) stays.
        mgr.prune_finished_at(175);
        assert!(mgr.get(&running.id).is_some());
        assert!(mgr.get(&j2.id).is_none());
        assert!(mgr.get(&j3.id).is_some());
    }
}
