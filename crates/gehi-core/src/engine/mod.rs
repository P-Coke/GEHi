//! 3-tier `GehiEngine` orchestrating `dbRoot.v5`, 4-level BFS packet resolution,
//! URL-deduplicated tile fetching, streaming GeoTIFF writing, XYZ rendering,
//! multi-feature catalog/selection workflows, and global flattened batch jobs.

pub mod batch;
pub mod catalog;
pub mod config;
pub mod dbroot;
pub mod download;
pub mod dump;
pub mod interactive;
pub mod preview;
pub mod query;
pub mod resolve;
pub mod types;

pub use batch::{
    BatchGpkgGroup, BatchGpkgLayerSpec, BatchGpkgTaskResult, BatchMbtilesTaskResult, BatchOptions,
    JobLedger, JobLedgerEntry, TaskLedgerStatus,
};
pub use catalog::{
    CatalogEntry, CatalogFeatureSummary, CatalogOptions, CatalogReport, FeatureSelectionRule,
    SelectionRule, WindowPick, compile_from_catalog_csv, compile_selection,
    compile_selection_with_preferred_source,
};
pub use config::{
    AvailabilityOptions, DateMatchPolicy, DownloadOptions, DumpOptions, EgressPoolConfig,
    EngineConfig, ImagerySource, ResolveOptions,
};
pub use interactive::{
    EncodedXyzTile, TileIdentifyReport, ViewportQaGrid, XyzOutputFormat, XyzRenderOptions,
};
pub use resolve::select_date_candidates;
pub use types::{
    AvailabilityResult, BatchDownloadTask, BatchTaskResult, DateCoverage, DbRootInfo, DoctorReport,
    DownloadPlan, DownloadReport, DumpReport, EngineMetrics, FeatureSpec, FetchedTile,
    PointQueryResult, ProgressCallback, ProgressEvent, ProgressPhase, ProvenanceReport,
    RasterBuffer, RenderedXyzTile, TilePlan, ZoomPointInfo,
};

use crate::bfs::{BfsMetrics, PacketFetcher};
use crate::cache::{CacheClearScope, CacheManager, CacheStats, PruneReport};
use crate::egress::{EgressConfig, EgressPool};
use crate::engine::resolve::compute_recommended_zoom;
use crate::engine::types::{EngineTelemetry, LoadedDbRoot};
use crate::error::{GehiError, Result};
use crate::proto::DbRoot;
use crate::raster::{RGB_TILE_BYTES, RgbTile};
use crate::tile::{Aoi, KeyholeTile};
use moka::future::Cache;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, Semaphore};

const MIN_TILE_FETCH_IN_FLIGHT: usize = 128;
const MAX_TILE_FETCH_IN_FLIGHT_CAP: usize = 2048;

pub(crate) type DecodedTileCacheKey = (String, u32, u32, bool);

/// Primary 3-tier engine for Google Earth Historical Imagery (`gehi-core`).
pub struct GehiEngine {
    pub(crate) config: EngineConfig,
    pub(crate) egress: Arc<EgressPool>,
    pub(crate) cache: Arc<CacheManager>,
    pub(crate) decoded_tiles: Option<Cache<DecodedTileCacheKey, Arc<RgbTile>>>,
    pub(crate) bfs_metrics: Arc<BfsMetrics>,
    pub(crate) packet_fetcher: PacketFetcher,
    pub(crate) telemetry: Arc<EngineTelemetry>,
    pub(crate) decode_sem: Arc<Semaphore>,
    pub(crate) dbroot: AsyncRwLock<Option<LoadedDbRoot>>,
    pub(crate) dbroot_sync: std::sync::RwLock<Option<Arc<DbRoot>>>,
    pub(crate) dbroot_refresh_lock: AsyncMutex<()>,
}

impl GehiEngine {
    /// Constructs a new [`GehiEngine`] with the configured cache and egress pool.
    ///
    /// Note: `base_url_override` is rejected unless `allow_custom_hosts == true`.
    pub fn new(cfg: EngineConfig) -> Result<Self> {
        if cfg.base_url_override.is_some() && !cfg.allow_custom_hosts {
            return Err(GehiError::invalid_input(
                "base_url_override requires allow_custom_hosts = true (intended only for tests/mock servers)",
            ));
        }

        let egresses = if cfg.egresses.is_empty() {
            vec![EgressConfig::default()]
        } else {
            cfg.egresses.clone()
        };

        let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
        let disable_system_proxy = cfg.disable_system_proxy || cfg.base_url_override.is_some();

        let egress =
            if cfg.allow_custom_hosts || disable_system_proxy || cfg.aimd_overrides.is_some() {
                EgressPool::with_options(
                    egresses,
                    timeout,
                    cfg.max_retries,
                    cfg.allow_custom_hosts,
                    disable_system_proxy,
                    cfg.aimd_overrides.clone(),
                )?
            } else {
                EgressPool::new(egresses, timeout, cfg.max_retries)?
            };
        let egress = Arc::new(egress);

        let cache = Arc::new(CacheManager::new(cfg.cache.clone())?);
        egress.warm_start_from_cache(&cache);
        let bfs_metrics = Arc::new(BfsMetrics::new());
        let packet_fetcher = PacketFetcher::new(
            Arc::clone(&egress),
            Arc::clone(&cache),
            cfg.base_url_override.clone(),
            Arc::clone(&bfs_metrics),
        );

        let decoded_tiles = if cfg.l1_decoded_tile_mb > 0 {
            let max_bytes = cfg.l1_decoded_tile_mb.saturating_mul(1024 * 1024);
            Some(
                Cache::builder()
                    .max_capacity(max_bytes)
                    .weigher(|_k: &DecodedTileCacheKey, _v: &Arc<RgbTile>| RGB_TILE_BYTES as u32)
                    .build(),
            )
        } else {
            None
        };

        Ok(Self {
            config: cfg,
            egress,
            cache,
            decoded_tiles,
            bfs_metrics,
            packet_fetcher,
            telemetry: Arc::new(EngineTelemetry::default()),
            decode_sem: Arc::new(Semaphore::new(decode_concurrency())),
            dbroot: AsyncRwLock::new(None),
            dbroot_sync: std::sync::RwLock::new(None),
            dbroot_refresh_lock: AsyncMutex::new(()),
        })
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Returns a shared reference to the engine's underlying [`EgressPool`] (for sharing with `WaybackClient`).
    pub fn egress_pool(&self) -> Arc<EgressPool> {
        Arc::clone(&self.egress)
    }

    /// Returns a shared reference to the engine's underlying [`CacheManager`] (for sharing with `WaybackClient`).
    pub fn cache_manager(&self) -> Arc<CacheManager> {
        Arc::clone(&self.cache)
    }

    /// Returns current `(entry_count, weighted_bytes)` of the optional decoded RGB L1 tile cache.
    pub fn decoded_tile_cache_stats(&self) -> (u64, u64) {
        match &self.decoded_tiles {
            Some(c) => (c.entry_count(), c.weighted_size()),
            None => (0, 0),
        }
    }

    /// Returns a snapshot of cumulative engine, BFS, tile, and egress metrics.
    pub fn metrics(&self) -> EngineMetrics {
        let bfs = self.bfs_metrics.snapshot();
        EngineMetrics {
            dbroot_fetches: self.telemetry.dbroot_fetches.load(Ordering::Relaxed),
            dbroot_cache_hits: self.telemetry.dbroot_cache_hits.load(Ordering::Relaxed),
            qp_requests_http: bfs.qp_requests_http,
            qp_cache_hits: bfs.qp_cache_hits,
            qp_packets_unique: bfs.qp_packets_unique,
            tile_requests_http: self.telemetry.tile_requests_http.load(Ordering::Relaxed),
            tile_cache_hits: self.telemetry.tile_cache_hits.load(Ordering::Relaxed),
            tile_not_found: self.telemetry.tile_not_found.load(Ordering::Relaxed),
            tile_invalid_jpeg: self.telemetry.tile_invalid_jpeg.load(Ordering::Relaxed),
            tile_bytes_downloaded: self.telemetry.tile_bytes_downloaded.load(Ordering::Relaxed),
            egress: self.egress.metrics(),
        }
    }

    pub async fn cache_stats(&self) -> Result<CacheStats> {
        self.cache.stats().await
    }

    pub async fn cache_prune(&self, max_bytes: u64) -> Result<PruneReport> {
        self.cache.prune(max_bytes).await
    }

    pub async fn cache_clear(&self, scope: CacheClearScope) -> Result<()> {
        match scope {
            CacheClearScope::All => {
                *self.dbroot.write().await = None;
                *self.dbroot_sync.write().unwrap_or_else(|p| p.into_inner()) = None;
                self.packet_fetcher.invalidate_parsed();
                if let Some(ref c) = self.decoded_tiles {
                    c.invalidate_all();
                }
            }
            CacheClearScope::DbRoot => {
                *self.dbroot.write().await = None;
                *self.dbroot_sync.write().unwrap_or_else(|p| p.into_inner()) = None;
            }
            CacheClearScope::Packets => {
                self.packet_fetcher.invalidate_parsed();
            }
            CacheClearScope::Tiles => {
                if let Some(ref c) = self.decoded_tiles {
                    c.invalidate_all();
                }
            }
            CacheClearScope::Negative => {}
        }
        self.cache.clear(scope).await
    }

    pub async fn flush(&self) -> Result<()> {
        if let Some(ref c) = self.decoded_tiles {
            c.run_pending_tasks().await;
        }
        self.cache.flush().await
    }

    pub(crate) fn effective_max_tiles(
        &self,
        override_max: Option<usize>,
        force_no_limit: bool,
    ) -> Option<usize> {
        if force_no_limit {
            None
        } else {
            override_max.or(self.config.default_max_tiles)
        }
    }

    pub(crate) fn effective_max_raster_bytes(&self, override_max: Option<u64>) -> u64 {
        override_max.unwrap_or(self.config.max_raster_bytes).max(1)
    }

    pub(crate) fn enumerate_tiles_with_budget(
        &self,
        aoi: &Aoi,
        zoom: u8,
        max_tiles_override: Option<usize>,
        force_no_limit: bool,
    ) -> Result<Vec<KeyholeTile>> {
        let effective_max = self.effective_max_tiles(max_tiles_override, force_no_limit);
        let bbox_count = aoi.bbox_tile_count(zoom)?;

        if let Some(max_t) = effective_max {
            // Fast pre-check for BBox (exact) or huge Geometry bounding boxes before allocation.
            let reject_early = match aoi {
                Aoi::BBox(_) => bbox_count > max_t as u64,
                Aoi::Geometry { .. } => bbox_count > 500_000 && bbox_count > max_t as u64,
            };
            if reject_early {
                let rec_zoom = compute_recommended_zoom(aoi, zoom, max_t);
                return Err(GehiError::budget_exceeded(format!(
                    "Requested AOI at zoom {zoom} requires ~{bbox_count} tiles, exceeding max_tiles guardrail ({max_t})"
                ))
                .with_details(serde_json::json!({
                    "estimated_tiles": bbox_count,
                    "max_tiles": max_t,
                    "recommended_zoom": rec_zoom
                })));
            }
        }

        let tiles = aoi.tiles_for_zoom(zoom)?;

        if let Some(max_t) = effective_max
            && tiles.len() > max_t
        {
            let rec_zoom = compute_recommended_zoom(aoi, zoom, max_t);
            return Err(GehiError::budget_exceeded(format!(
                "Requested AOI at zoom {zoom} requires {} tiles, exceeding max_tiles guardrail ({max_t})",
                tiles.len()
            ))
            .with_details(serde_json::json!({
                "estimated_tiles": tiles.len(),
                "max_tiles": max_t,
                "recommended_zoom": rec_zoom
            })));
        }

        Ok(tiles)
    }

    pub(crate) fn max_tile_in_flight(&self) -> usize {
        self.egress
            .total_max_concurrency()
            .clamp(MIN_TILE_FETCH_IN_FLIGHT, MAX_TILE_FETCH_IN_FLIGHT_CAP)
    }
}

fn decode_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 64)
}
