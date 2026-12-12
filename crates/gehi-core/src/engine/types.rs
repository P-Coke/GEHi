//! Public data/report structs and internal telemetry types for `GehiEngine`.

use crate::cache::CacheStats;
use crate::egress::EgressMetrics;
use crate::engine::config::{DateMatchPolicy, DownloadOptions, ImagerySource};
use crate::error::GehiError;
use crate::proto::{DatedTileRecord, DbRoot};
use crate::raster::{RasterGridSpec, RgbTile};
use crate::tile::{Aoi, BBox, KeyholeTile, PackedDate};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Execution phase reported in [`ProgressEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressPhase {
    DbRoot,
    ResolvingPackets,
    FetchingTiles,
    WritingRaster,
    Reprojecting,
    Completed,
}

/// Structured progress update emitted to [`ProgressCallback`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub phase: ProgressPhase,
    pub completed: usize,
    pub total: usize,
    pub failed: usize,
    pub cached: usize,
    pub bytes_downloaded: u64,
    pub message: String,
}

/// Thread-safe callback invoked with progress updates during long-running operations.
pub type ProgressCallback = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

/// Metadata plan for a single target Keyhole tile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TilePlan {
    pub target_tile: KeyholeTile,
    pub got_tile: Option<KeyholeTile>,
    pub record: Option<DatedTileRecord>,
    pub candidates: Vec<DatedTileRecord>,
    pub url: Option<String>,
    pub is_fallback_zoom: bool,
    pub is_exact_date: bool,
    pub is_cached: bool,
    pub copyright: Option<String>,
}

/// Fetched tile payload returned by [`crate::engine::GehiEngine::fetch_tiles`].
#[derive(Debug, Clone)]
pub struct FetchedTile {
    pub plan: TilePlan,
    pub actual_record: Option<DatedTileRecord>,
    pub jpeg_bytes: Option<Vec<u8>>,
    pub rgb: Option<RgbTile>,
    pub from_cache: bool,
    pub error: Option<String>,
}

/// In-memory composited raster returned by [`crate::engine::GehiEngine::fetch_raster_buffer`].
#[derive(Debug, Clone)]
pub struct RasterBuffer {
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub data: Vec<u8>,
    pub grid: RasterGridSpec,
    pub bounds: BBox,
    pub crs: String,
    pub total_tiles: usize,
    pub resolved_tiles: usize,
    pub missing_tiles: usize,
    pub actual_dates: Vec<String>,
}

/// Rendered Web Mercator (EPSG:3857) XYZ slippy tile returned by [`crate::engine::GehiEngine::render_xyz_tile`].
#[derive(Debug, Clone)]
pub struct RenderedXyzTile {
    pub z: u8,
    pub x: u32,
    pub y: u32,
    pub bounds: BBox,
    pub rgba: Vec<u8>,
    pub png_bytes: Vec<u8>,
    pub source_tiles: usize,
    pub actual_dates: Vec<String>,
}

/// Dry-run download plan returned by [`crate::engine::GehiEngine::plan_download`] (zero imagery HTTP requests).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadPlan {
    pub zoom: u8,
    pub target_date: Option<String>,
    pub match_policy: DateMatchPolicy,
    pub total_tiles: usize,
    pub resolved_tiles: usize,
    pub missing_tiles: usize,
    pub cached_tiles: usize,
    pub network_tiles: usize,
    pub unique_urls: usize,
    pub dedup_saved: usize,
    pub exact_date_ratio: f64,
    pub fallback_zoom_tiles: usize,
    pub actual_dates: Vec<String>,
    pub estimated_bytes: u64,
    pub raster_width: u32,
    pub raster_height: u32,
    pub bounds: BBox,
    pub pixel_size: f64,
    pub budget_exceeded: bool,
    pub max_tiles: Option<usize>,
    pub recommended_zoom: Option<u8>,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
}

/// Scientific provenance metadata for a downloaded GeoTIFF.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvenanceReport {
    pub tool: String,
    pub version: String,
    pub created_at_utc: String,
    pub dbroot_id: String,
    pub quadtree_version: u32,
    pub zoom: u8,
    pub target_date: Option<String>,
    pub match_policy: DateMatchPolicy,
    pub bounds: BBox,
    pub crs: String,
    pub geotransform: [f64; 6],
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub total_tiles: usize,
    pub downloaded_tiles: usize,
    pub cached_tiles: usize,
    pub missing_tiles: usize,
    pub fallback_zoom_tiles: usize,
    pub unique_urls: usize,
    pub dedup_saved: usize,
    pub exact_date_ratio: f64,
    pub actual_date_counts: BTreeMap<String, usize>,
    pub providers: BTreeMap<u32, String>,
    /// Effective GeoTIFF compression actually written (`"jpeg_passthrough"`, `"deflate"`, `"zstd"`, `"lzw"`, `"jpeg"`, `"none"`).
    #[serde(default)]
    pub effective_compression: String,
    /// Whether the output pixel grid was snapped outward to native 256px tile boundaries (e.g. `jpeg_passthrough`).
    #[serde(default)]
    pub grid_snapped_to_tiles: bool,
}

/// Final report returned by [`crate::engine::GehiEngine::download_geotiff`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadReport {
    pub out_path: PathBuf,
    pub crs: String,
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub bytes_written: u64,
    pub geotransform: [f64; 6],
    pub bounds: BBox,
    pub total_tiles: usize,
    pub resolved_tiles: usize,
    pub downloaded_tiles: usize,
    pub cached_tiles: usize,
    pub missing_tiles: usize,
    pub fallback_zoom_tiles: usize,
    pub unique_urls: usize,
    pub dedup_saved: usize,
    pub exact_date_ratio: f64,
    pub actual_dates: Vec<String>,
    pub world_file_path: Option<PathBuf>,
    pub preview_png_path: Option<PathBuf>,
    pub provenance_path: Option<PathBuf>,
    pub provenance: ProvenanceReport,
    pub elapsed_ms: u64,
    /// Effective GeoTIFF compression actually written (`"jpeg_passthrough"`, `"deflate"`, `"zstd"`, `"lzw"`, `"jpeg"`, `"none"`).
    #[serde(default)]
    pub effective_compression: String,
    /// Whether the output pixel grid was snapped outward to native 256px tile boundaries (e.g. `jpeg_passthrough`).
    #[serde(default)]
    pub grid_snapped_to_tiles: bool,
}

/// Summary returned by [`crate::engine::GehiEngine::dump_tiles`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DumpReport {
    pub out_dir: PathBuf,
    pub total_tiles: usize,
    pub written_tiles: usize,
    pub cached_tiles: usize,
    pub missing_tiles: usize,
    pub bytes_written: u64,
    pub manifest_path: Option<PathBuf>,
    pub elapsed_ms: u64,
}

/// Summary metadata for the active `dbRoot.v5`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbRootInfo {
    pub root_id: String,
    pub quadtree_version: u32,
    pub provider_count: usize,
    pub last_modified: Option<String>,
    pub fetched_at: u64,
    pub from_cache: bool,
}

/// Connectivity, cache, and dependency health report returned by [`crate::engine::GehiEngine::doctor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub healthy: bool,
    pub dbroot: Option<DbRootInfo>,
    pub dbroot_error: Option<String>,
    pub egress_count: usize,
    pub egress_metrics: Vec<EgressMetrics>,
    pub cache_stats: CacheStats,
    pub gdalwarp_path: Option<PathBuf>,
    pub rtt_ms: f64,
}

/// Per-zoom availability details returned inside [`PointQueryResult`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoomPointInfo {
    pub zoom: u8,
    pub tile_path: String,
    pub got_tile_path: Option<String>,
    pub is_fallback: bool,
    pub dates: Vec<String>,
    pub dated_tiles: Vec<DatedTileRecord>,
}

/// Multi-zoom point history query result returned by [`crate::engine::GehiEngine::query_point`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointQueryResult {
    pub lon: f64,
    pub lat: f64,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub all_dates: Vec<String>,
    pub per_zoom: Vec<ZoomPointInfo>,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
    pub qp_packets_unique: u64,
}

/// Coverage summary for a single historical imagery date across an AOI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DateCoverage {
    pub date: String,
    pub packed_date: PackedDate,
    pub tile_count: usize,
    pub coverage_ratio: f64,
    pub providers: Vec<u32>,
}

/// AOI historical imagery availability summary returned by [`crate::engine::GehiEngine::query_availability`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvailabilityResult {
    pub zoom: u8,
    pub bounds: BBox,
    pub total_tiles: usize,
    pub tiles_with_data: usize,
    pub dates: Vec<DateCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson: Option<serde_json::Value>,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
}

/// Cumulative runtime telemetry for [`crate::engine::GehiEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineMetrics {
    pub dbroot_fetches: u64,
    pub dbroot_cache_hits: u64,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
    pub qp_packets_unique: u64,
    pub tile_requests_http: u64,
    pub tile_cache_hits: u64,
    pub tile_not_found: u64,
    pub tile_invalid_jpeg: u64,
    pub tile_bytes_downloaded: u64,
    pub egress: Vec<EgressMetrics>,
}

/// Named geographic feature input for multi-feature catalog queries and selection compilation.
#[derive(Debug, Clone)]
pub struct FeatureSpec {
    pub id: String,
    pub aoi: Aoi,
    pub properties: BTreeMap<String, serde_json::Value>,
}

impl FeatureSpec {
    pub fn new(id: impl Into<String>, aoi: Aoi) -> Self {
        Self {
            id: id.into(),
            aoi,
            properties: BTreeMap::new(),
        }
    }
}

/// Single task in [`crate::engine::GehiEngine::download_batch`].
#[derive(Debug, Clone)]
pub struct BatchDownloadTask {
    pub id: String,
    pub aoi: Aoi,
    pub zoom: u8,
    pub out_path: PathBuf,
    pub options: DownloadOptions,
    pub source: ImagerySource,
}

/// Result of a single task in [`crate::engine::GehiEngine::download_batch`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchTaskResult {
    pub id: String,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<DownloadReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<GehiError>,
}

// ---------------------------------------------------------------------------
// Internal Engine State
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct EngineTelemetry {
    pub(crate) dbroot_fetches: AtomicU64,
    pub(crate) dbroot_cache_hits: AtomicU64,
    pub(crate) tile_requests_http: AtomicU64,
    pub(crate) tile_cache_hits: AtomicU64,
    pub(crate) tile_not_found: AtomicU64,
    pub(crate) tile_invalid_jpeg: AtomicU64,
    pub(crate) tile_bytes_downloaded: AtomicU64,
}

/// Isolated per-job telemetry so concurrent downloads never pollute each other's counters.
#[derive(Default)]
pub(crate) struct JobTelemetry {
    pub(crate) downloaded_tiles: AtomicUsize,
    pub(crate) cached_tiles: AtomicUsize,
    pub(crate) bytes_downloaded: AtomicU64,
}

impl JobTelemetry {
    pub(crate) fn record_http(&self, bytes: u64) {
        self.downloaded_tiles.fetch_add(1, Ordering::Relaxed);
        self.bytes_downloaded.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn record_cache_hit(&self) {
        self.cached_tiles.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn downloaded_tiles(&self) -> usize {
        self.downloaded_tiles.load(Ordering::Relaxed)
    }

    pub(crate) fn cached_tiles(&self) -> usize {
        self.cached_tiles.load(Ordering::Relaxed)
    }

    pub(crate) fn bytes_downloaded(&self) -> u64 {
        self.bytes_downloaded.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub(crate) struct LoadedDbRoot {
    pub(crate) parsed: Arc<DbRoot>,
    pub(crate) info: DbRootInfo,
}

pub(crate) type FetchedSourcePayload = (DatedTileRecord, Arc<Vec<u8>>, Option<Arc<RgbTile>>, bool);
