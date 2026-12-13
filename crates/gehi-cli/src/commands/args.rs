use crate::output::{OutputFormat, ProgressMode};
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use gehi_core::{BigTiffMode, CacheMode, ResampleMode};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "gehi",
    version,
    about = "Agent-native Google Earth & Esri Wayback Historical Imagery CLI",
    propagate_version = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliCacheMode {
    #[value(alias = "meta_only", alias = "meta-only")]
    Meta,
    Full,
    Off,
}

impl From<CliCacheMode> for CacheMode {
    fn from(value: CliCacheMode) -> Self {
        match value {
            CliCacheMode::Meta => Self::MetaOnly,
            CliCacheMode::Full => Self::Full,
            CliCacheMode::Off => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliCompression {
    Deflate,
    Zstd,
    Lzw,
    Jpeg,
    #[value(name = "jpeg-passthrough", alias = "jpeg_passthrough")]
    JpegPassthrough,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliResample {
    Nearest,
    Bilinear,
}

impl From<CliResample> for ResampleMode {
    fn from(value: CliResample) -> Self {
        match value {
            CliResample::Nearest => Self::Nearest,
            CliResample::Bilinear => Self::Bilinear,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliBigTiff {
    Auto,
    Yes,
    No,
}

impl From<CliBigTiff> for BigTiffMode {
    fn from(value: CliBigTiff) -> Self {
        match value {
            CliBigTiff::Auto => Self::Auto,
            CliBigTiff::Yes => Self::ForceBigTiff,
            CliBigTiff::No => Self::Classic,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliCacheClearScope {
    All,
    Meta,
    Tiles,
    Dbroot,
    Packets,
    Negative,
}

impl CliCacheClearScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Meta => "meta",
            Self::Tiles => "tiles",
            Self::Dbroot => "dbroot",
            Self::Packets => "packets",
            Self::Negative => "negative",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CliSource {
    #[default]
    #[value(alias = "ge", alias = "google_earth")]
    Google,
    #[value(alias = "esri", alias = "esri_wayback")]
    Wayback,
    #[value(alias = "both")]
    All,
}

impl CliSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Wayback => "wayback",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum CliPackFormat {
    #[default]
    #[value(alias = "tiff", alias = "geotiff")]
    Tif,
    #[value(alias = "geopackage")]
    Gpkg,
    Mbtiles,
}

#[derive(Debug, Clone, Args)]
pub struct GlobalArgs {
    /// Upstream HTTP/HTTPS/SOCKS5 proxy URL (repeatable or comma-separated via GEHI_PROXIES)
    #[arg(
        long = "proxy",
        global = true,
        env = "GEHI_PROXIES",
        value_delimiter = ',',
        action = ArgAction::Append,
        value_name = "URL"
    )]
    pub proxies: Vec<String>,

    /// Path to multi-proxy pool config file (plain-text, JSON, or TOML)
    #[arg(long = "proxy-file", global = true, value_name = "FILE")]
    pub proxy_file: Option<PathBuf>,

    /// Prepend a direct (non-proxied) egress slot alongside configured proxies
    #[arg(long = "include-direct", global = true, default_value_t = false)]
    pub include_direct: bool,

    /// Explicit direct mode: disables system proxy detection and ignores configured proxies
    #[arg(long = "no-proxy", global = true, default_value_t = false)]
    pub no_proxy: bool,

    /// Cache mode: meta (default for CLI), full (default for `serve`, + tiles.sqlite), or off (L1 RAM only)
    #[arg(long = "cache", global = true, value_enum)]
    pub cache: Option<CliCacheMode>,

    /// Persistent cache directory (default: platform cache dir e.g. %LOCALAPPDATA%/gehi/cache)
    #[arg(
        long = "cache-dir",
        global = true,
        env = "GEHI_CACHE_DIR",
        value_name = "DIR"
    )]
    pub cache_dir: Option<PathBuf>,

    /// Maximum tile cache size in GiB (used in full cache mode; default: 10.0 CLI / 2.0 serve)
    #[arg(
        long = "max-cache-gb",
        global = true,
        env = "GEHI_MAX_CACHE_GB",
        value_name = "F64"
    )]
    pub max_cache_gb: Option<f64>,

    /// Number of persistent HTTP/2 connections per egress (1..=16; default: 8 CLI / 2 serve)
    #[arg(long = "connections", global = true, value_name = "N")]
    pub connections: Option<usize>,

    /// Minimum per-egress AIMD concurrency window
    #[arg(long = "min-concurrency", global = true, value_name = "N")]
    pub min_concurrency: Option<usize>,

    /// Maximum per-egress AIMD concurrency window
    #[arg(long = "max-concurrency", global = true, value_name = "N")]
    pub max_concurrency: Option<usize>,

    /// Per-request HTTP timeout in seconds
    #[arg(
        long = "timeout-secs",
        global = true,
        default_value_t = 30,
        value_name = "SECS"
    )]
    pub timeout_secs: u64,

    /// Output format on stdout (default: json)
    #[arg(long = "format", global = true, value_enum, default_value_t = OutputFormat::Json)]
    pub format: OutputFormat,

    /// Shorthand flag forcing JSON envelope output on stdout
    #[arg(long = "json", global = true, default_value_t = false)]
    pub json: bool,

    /// Progress reporting mode on stderr (never writes to stdout)
    #[arg(long = "progress", global = true, value_enum, value_name = "MODE")]
    pub progress: Option<ProgressMode>,
}

impl GlobalArgs {
    pub fn effective_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            self.format
        }
    }

    pub fn effective_cache_mode(&self, default: CacheMode) -> CacheMode {
        self.cache.map(Into::into).unwrap_or(default)
    }

    pub fn effective_max_cache_gb(&self, default: f64) -> f64 {
        self.max_cache_gb.unwrap_or(default)
    }

    pub fn effective_connections(&self, default: usize) -> usize {
        self.connections.unwrap_or(default)
    }
}

#[derive(Debug, Clone, Args)]
pub struct AoiArgs {
    /// Bounding box in EPSG:4326 degrees: west,south,east,north
    #[arg(long = "bbox", allow_hyphen_values = true, value_name = "W,S,E,N")]
    pub bbox: Option<String>,

    /// Vector file describing the area of interest (.geojson, .shp, .gpkg, .kml, .kmz, .wkt)
    #[arg(long = "aoi", value_name = "FILE")]
    pub aoi: Option<PathBuf>,

    /// Inline WKT geometry string (e.g. "POLYGON((...))")
    #[arg(long = "wkt", value_name = "WKT")]
    pub wkt: Option<String>,

    /// Attribute/column name to use as feature_id when reading multi-feature vector files
    #[arg(long = "id-field", value_name = "COL")]
    pub id_field: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Probe connectivity, dbRoot.v5 latency/epoch, cache stats, egresses, and gdalwarp availability
    Doctor,

    /// Query available historical imagery dates for a point or AOI
    Dates(DatesArgs),

    /// Query multi-feature historical imagery catalog and export CSV / Year x Feature coverage matrix
    Catalog(CatalogArgs),

    /// Dry-run download planner (zero imagery HTTP requests)
    Plan(PlanArgs),

    /// Download historical imagery into GeoTIFF, GeoPackage, or MBTiles with optional COG/overviews
    Download(DownloadArgs),

    /// Execute batch downloads from JSONL, catalog.csv, or declarative SelectionRule JSON via Global Flattened Scheduler
    Batch(BatchArgs),

    /// Dump validated raw Keyhole JPEG tiles to a directory
    Dump(DumpArgs),

    /// Inspect, prune, or clear local caches
    Cache(CacheArgs),

    /// Run a local high-performance HTTP XYZ tile and control-plane server (for QGIS / GIS apps)
    Serve(ServeArgs),
}

impl Command {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Doctor => "doctor",
            Self::Dates(_) => "dates",
            Self::Catalog(_) => "catalog",
            Self::Plan(_) => "plan",
            Self::Download(_) => "download",
            Self::Batch(_) => "batch",
            Self::Dump(_) => "dump",
            Self::Cache(c) => match c.action {
                CacheSubcommand::Stats => "cache.stats",
                CacheSubcommand::Prune(_) => "cache.prune",
                CacheSubcommand::Clear(_) => "cache.clear",
            },
            Self::Serve(_) => "serve",
        }
    }
}

#[derive(Debug, Args)]
pub struct DatesArgs {
    /// Geographic point in EPSG:4326 degrees: lon,lat (longitude first!)
    #[arg(long = "point", allow_hyphen_values = true, value_name = "LON,LAT")]
    pub point: Option<String>,

    /// Bounding box in EPSG:4326 degrees: west,south,east,north
    #[arg(long = "bbox", allow_hyphen_values = true, value_name = "W,S,E,N")]
    pub bbox: Option<String>,

    /// Vector file describing the area of interest (.geojson, .shp, .gpkg, .kml, .kmz, .wkt)
    #[arg(long = "aoi", value_name = "FILE")]
    pub aoi: Option<PathBuf>,

    /// Inline WKT geometry string
    #[arg(long = "wkt", value_name = "WKT")]
    pub wkt: Option<String>,

    /// Attribute/column name to use as feature_id when reading vector files
    #[arg(long = "id-field", value_name = "COL")]
    pub id_field: Option<String>,

    /// Target zoom level (required for AOI queries; pins min=max for --point)
    #[arg(short = 'z', long = "zoom", value_name = "ZOOM")]
    pub zoom: Option<u8>,

    /// Minimum zoom level for --point queries (default: 14)
    #[arg(long = "min-zoom", value_name = "ZOOM")]
    pub min_zoom: Option<u8>,

    /// Maximum zoom level for --point queries (default: 19)
    #[arg(long = "max-zoom", value_name = "ZOOM")]
    pub max_zoom: Option<u8>,

    /// Inclusive start date filter (YYYY-MM-DD)
    #[arg(long = "from", value_name = "YYYY-MM-DD")]
    pub from: Option<String>,

    /// Inclusive end date filter (YYYY-MM-DD)
    #[arg(long = "to", value_name = "YYYY-MM-DD")]
    pub to: Option<String>,

    /// Minimum AOI tile coverage ratio in [0.0, 1.0]
    #[arg(long = "min-coverage", default_value_t = 0.0, value_name = "0..1")]
    pub min_coverage: f64,

    /// Ancestor zoom levels to search when target zoom lacks dated imagery (0..=8; typical 0..2)
    #[arg(long = "fallback-levels", default_value_t = 0, value_name = "N")]
    pub fallback_levels: u8,

    /// Imagery source: google (default), wayback, or all (merges Google Earth + Esri Wayback)
    #[arg(long = "source", value_enum, default_value_t = CliSource::Google)]
    pub source: CliSource,

    /// Optional path to write GeoJSON FeatureCollection of tile footprints / dates
    #[arg(long = "out-geojson", value_name = "PATH")]
    pub out_geojson: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct CatalogArgs {
    #[command(flatten)]
    pub aoi: AoiArgs,

    /// Target zoom level (default: 16)
    #[arg(short = 'z', long = "zoom", default_value_t = 16, value_name = "ZOOM")]
    pub zoom: u8,

    /// Inclusive start date filter (YYYY-MM-DD)
    #[arg(long = "from", value_name = "YYYY-MM-DD")]
    pub from: Option<String>,

    /// Inclusive end date filter (YYYY-MM-DD)
    #[arg(long = "to", value_name = "YYYY-MM-DD")]
    pub to: Option<String>,

    /// Minimum per-feature tile coverage ratio in [0.0, 1.0]
    #[arg(long = "min-coverage", default_value_t = 0.0, value_name = "0..1")]
    pub min_coverage: f64,

    /// Imagery source: google (default), wayback, or all
    #[arg(long = "source", value_enum, default_value_t = CliSource::Google)]
    pub source: CliSource,

    /// Provider include regex/substring filter (repeatable)
    #[arg(long = "provider-include", action = ArgAction::Append, value_name = "PAT")]
    pub provider_include: Vec<String>,

    /// Provider exclude regex/substring filter (repeatable)
    #[arg(long = "provider-exclude", action = ArgAction::Append, value_name = "PAT")]
    pub provider_exclude: Vec<String>,

    /// Ancestor zoom fallback depth (0..=8)
    #[arg(long = "fallback-levels", default_value_t = 0, value_name = "N")]
    pub fallback_levels: u8,

    /// Total tile budget guardrail across all features (default: 5000; 0 = unlimited)
    #[arg(long = "max-tiles", default_value_t = 5000, value_name = "N")]
    pub max_tiles: usize,

    /// Optional path to write long-format selectable catalog CSV
    #[arg(long = "out-csv", value_name = "PATH")]
    pub out_csv: Option<PathBuf>,

    /// Optional path to write Year x Feature coverage matrix CSV
    #[arg(long = "out-matrix", value_name = "PATH")]
    pub out_matrix: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct PlanArgs {
    #[command(flatten)]
    pub aoi: AoiArgs,

    /// Target zoom level (0..=30 for Google, 0..=23 for Wayback)
    #[arg(short = 'z', long = "zoom", value_name = "ZOOM")]
    pub zoom: u8,

    /// Target imagery date (YYYY-MM-DD or latest)
    #[arg(
        long = "date",
        default_value = "latest",
        value_name = "YYYY-MM-DD|latest"
    )]
    pub date: String,

    /// Date match policy: exact, on_or_before, closest, on_or_after
    #[arg(long = "match", default_value = "on_or_before", value_name = "POLICY")]
    pub match_policy: String,

    /// Optional maximum calendar-day offset allowed from target date
    #[arg(long = "max-date-diff-days", value_name = "DAYS")]
    pub max_date_diff_days: Option<u32>,

    /// Ancestor zoom fallback depth (0..=8; typical 0..2)
    #[arg(long = "fallback-levels", default_value_t = 0, value_name = "N")]
    pub fallback_levels: u8,

    /// Tile budget guardrail (default: 5000; 0 = unlimited)
    #[arg(long = "max-tiles", default_value_t = 5000, value_name = "N")]
    pub max_tiles: usize,

    /// Imagery source: google (default), wayback, or all
    #[arg(long = "source", value_enum, default_value_t = CliSource::Google)]
    pub source: CliSource,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    #[command(flatten)]
    pub aoi: AoiArgs,

    /// Target zoom level (0..=30 for Google, 0..=23 for Wayback)
    #[arg(short = 'z', long = "zoom", value_name = "ZOOM")]
    pub zoom: u8,

    /// Target date(s): YYYY-MM-DD, latest, or comma-separated dates
    #[arg(
        long = "date",
        default_value = "latest",
        value_name = "YYYY-MM-DD|latest"
    )]
    pub date: String,

    /// Date match policy: exact, on_or_before, closest, on_or_after
    #[arg(long = "match", default_value = "on_or_before", value_name = "POLICY")]
    pub match_policy: String,

    /// Optional maximum calendar-day offset allowed from target date
    #[arg(long = "max-date-diff-days", value_name = "DAYS")]
    pub max_date_diff_days: Option<u32>,

    /// Ancestor zoom fallback depth (0..=8; typical 0..2)
    #[arg(long = "fallback-levels", default_value_t = 0, value_name = "N")]
    pub fallback_levels: u8,

    /// Output path (GeoTIFF/GPKG/MBTiles file, or directory when downloading multiple dates as tif)
    #[arg(short = 'o', long = "output", value_name = "PATH")]
    pub output: PathBuf,

    /// Imagery source: google (default) or wayback
    #[arg(long = "source", value_enum, default_value_t = CliSource::Google)]
    pub source: CliSource,

    /// Output container format: tif (default), gpkg (lossless GeoPackage), or mbtiles (MBTiles 1.3)
    #[arg(long = "pack", value_enum, default_value_t = CliPackFormat::Tif)]
    pub pack: CliPackFormat,

    /// Build pure-Rust tiled multi-level overview pyramid in output GeoTIFF
    #[arg(long = "overviews", default_value_t = false)]
    pub overviews: bool,

    /// Build Cloud Optimized GeoTIFF (uses gdal_translate -of COG when available, else pure-Rust tiled overviews)
    #[arg(long = "cog", default_value_t = false)]
    pub cog: bool,

    /// Maximum in-memory raster/stripe allocation in MiB (default: 512)
    #[arg(long = "max-raster-mb", value_name = "MB")]
    pub max_raster_mb: Option<u64>,

    /// GeoTIFF block compression method (default: jpeg-passthrough; auto-falls back to deflate when alpha/clip/crs/fallback/preview is active)
    #[arg(long = "compression", value_enum, default_value_t = CliCompression::JpegPassthrough)]
    pub compression: CliCompression,

    /// JPEG compression quality (1..=100, used when --compression jpeg)
    #[arg(long = "jpeg-quality", default_value_t = 90, value_name = "1..100")]
    pub jpeg_quality: u8,

    /// Write 4-band RGBA GeoTIFF with validity alpha channel
    #[arg(long = "alpha", default_value_t = false, conflicts_with = "no_alpha")]
    pub alpha: bool,

    /// Write 3-band RGB GeoTIFF without alpha channel (default)
    #[arg(long = "no-alpha", default_value_t = false, conflicts_with = "alpha")]
    pub no_alpha: bool,

    /// Clip output pixels outside polygon AOI geometry
    #[arg(long = "clip-aoi", default_value_t = false)]
    pub clip_aoi: bool,

    /// Target CRS (e.g. EPSG:3857); uses gdalwarp when not EPSG:4326
    #[arg(long = "crs", value_name = "EPSG:...")]
    pub crs: Option<String>,

    /// Tile budget guardrail (default: 5000; 0 = unlimited)
    #[arg(long = "max-tiles", default_value_t = 5000, value_name = "N")]
    pub max_tiles: usize,

    /// Optional path (or directory for multi-date) to write a downsampled preview PNG
    #[arg(long = "preview-png", value_name = "PATH")]
    pub preview_png: Option<PathBuf>,

    /// Maximum longest-edge pixels for --preview-png (default: 1024)
    #[arg(long = "preview-max-edge", default_value_t = 1024, value_name = "PX")]
    pub preview_max_edge: u32,

    /// Write scientific provenance JSON sidecar (`<output>.provenance.json`)
    #[arg(long = "provenance", default_value_t = false)]
    pub provenance: bool,

    /// Write STAC 1.0.0 Item JSON sidecar (`<output>.stac.json`)
    #[arg(long = "stac", default_value_t = false)]
    pub stac: bool,

    /// Write sibling .tfw world file alongside GeoTIFF
    #[arg(long = "world-file", default_value_t = false)]
    pub world_file: bool,

    /// Resampling filter for parent fallback tiles
    #[arg(long = "resample", value_enum, default_value_t = CliResample::Nearest)]
    pub resample: CliResample,

    /// BigTIFF policy (auto, yes, no)
    #[arg(long = "bigtiff", value_enum, default_value_t = CliBigTiff::Auto)]
    pub bigtiff: CliBigTiff,

    /// Allow overwriting existing output file(s) and sidecars
    #[arg(long = "overwrite", default_value_t = false)]
    pub overwrite: bool,
}

#[derive(Debug, Args)]
pub struct BatchArgs {
    /// Path to task manifest file (JSONL or catalog.csv with select==1)
    #[arg(long = "tasks", value_name = "FILE", conflicts_with = "manifest")]
    pub tasks: Option<PathBuf>,

    /// Alias for --tasks: path to JSONL or catalog.csv manifest (auto-detected)
    #[arg(long = "manifest", value_name = "FILE", conflicts_with = "tasks")]
    pub manifest: Option<PathBuf>,

    /// Vector AOI file (required with catalog.csv or --spec declarative selection)
    #[arg(long = "aoi", value_name = "FILE")]
    pub aoi: Option<PathBuf>,

    /// Attribute/column name to use as feature_id when reading --aoi
    #[arg(long = "id-field", value_name = "COL")]
    pub id_field: Option<String>,

    /// Declarative SelectionRule JSON file (used with --aoi)
    #[arg(long = "spec", value_name = "RULES_JSON")]
    pub spec: Option<PathBuf>,

    /// Target zoom level when compiling --spec rules (default: 16)
    #[arg(short = 'z', long = "zoom", value_name = "ZOOM")]
    pub zoom: Option<u8>,

    /// Output directory for compiled tasks (catalog.csv / --spec / --pack gpkg)
    #[arg(short = 'o', long = "out-dir", alias = "output", value_name = "DIR")]
    pub out_dir: Option<PathBuf>,

    /// Imagery source: google (default) or wayback
    #[arg(long = "source", value_enum, default_value_t = CliSource::Google)]
    pub source: CliSource,

    /// Output container format: tif (default), gpkg (packs multi-date per feature into <feature_id>.gpkg), or mbtiles
    #[arg(long = "pack", value_enum, default_value_t = CliPackFormat::Tif)]
    pub pack: CliPackFormat,

    /// Build pure-Rust tiled overview pyramids for GeoTIFF outputs
    #[arg(long = "overviews", default_value_t = false)]
    pub overviews: bool,

    /// Build Cloud Optimized GeoTIFFs (gdal_translate -of COG with pure-Rust fallback)
    #[arg(long = "cog", default_value_t = false)]
    pub cog: bool,

    /// Persistent job ledger directory (writes job_state.jsonl, failed_tasks.jsonl, failed_tasks.csv)
    #[arg(long = "job-dir", value_name = "DIR")]
    pub job_dir: Option<PathBuf>,

    /// Resume a previous batch job from its job ledger directory
    #[arg(long = "resume", value_name = "JOB_DIR")]
    pub resume: Option<PathBuf>,

    /// When resuming, only retry failed tasks marked retryable=true
    #[arg(long = "retry-only-retryable", default_value_t = false)]
    pub retry_only_retryable: bool,

    /// Maximum active tasks per flattened batch wave (1..=32, default: 16)
    #[arg(long = "max-active-tasks", default_value_t = 16, value_name = "N")]
    pub max_active_tasks: usize,

    /// Maximum decoded tile RAM budget per wave in MiB (default: 512)
    #[arg(long = "max-ram-mb", default_value_t = 512, value_name = "MB")]
    pub max_ram_mb: u64,

    /// Maximum in-memory raster allocation per task in MiB
    #[arg(long = "max-raster-mb", value_name = "MB")]
    pub max_raster_mb: Option<u64>,

    /// Default tile budget guardrail per task when omitted in JSONL (default: 5000; 0 = unlimited)
    #[arg(long = "max-tiles", default_value_t = 5000, value_name = "N")]
    pub max_tiles: usize,

    /// GeoTIFF block compression method (for compiled tasks; default: jpeg-passthrough with automatic deflate fallback)
    #[arg(long = "compression", value_enum, default_value_t = CliCompression::JpegPassthrough)]
    pub compression: CliCompression,

    /// JPEG compression quality (1..=100)
    #[arg(long = "jpeg-quality", default_value_t = 90, value_name = "1..100")]
    pub jpeg_quality: u8,

    /// Write 4-band RGBA GeoTIFF with validity alpha channel
    #[arg(long = "alpha", default_value_t = false)]
    pub alpha: bool,

    /// Clip output pixels outside polygon AOI geometry
    #[arg(long = "clip-aoi", default_value_t = false)]
    pub clip_aoi: bool,

    /// Target CRS (e.g. EPSG:3857)
    #[arg(long = "crs", value_name = "EPSG:...")]
    pub crs: Option<String>,

    /// Write provenance JSON sidecars
    #[arg(long = "provenance", default_value_t = false)]
    pub provenance: bool,

    /// Write STAC 1.0.0 Collection and Items into this directory
    #[arg(long = "out-stac", value_name = "DIR")]
    pub out_stac: Option<PathBuf>,

    /// Write sibling .tfw world files
    #[arg(long = "world-file", default_value_t = false)]
    pub world_file: bool,

    /// Resampling filter for parent fallback tiles
    #[arg(long = "resample", value_enum, default_value_t = CliResample::Nearest)]
    pub resample: CliResample,

    /// BigTIFF policy
    #[arg(long = "bigtiff", value_enum, default_value_t = CliBigTiff::Auto)]
    pub bigtiff: CliBigTiff,

    /// Allow overwriting existing output files by default
    #[arg(long = "overwrite", default_value_t = false)]
    pub overwrite: bool,
}

#[derive(Debug, Args)]
pub struct DumpArgs {
    #[command(flatten)]
    pub aoi: AoiArgs,

    /// Target Keyhole zoom level (0..=30)
    #[arg(short = 'z', long = "zoom", value_name = "ZOOM")]
    pub zoom: u8,

    /// Target imagery date (YYYY-MM-DD or latest)
    #[arg(
        long = "date",
        default_value = "latest",
        value_name = "YYYY-MM-DD|latest"
    )]
    pub date: String,

    /// Date match policy: exact, on_or_before, closest, on_or_after
    #[arg(long = "match", default_value = "on_or_before", value_name = "POLICY")]
    pub match_policy: String,

    /// Optional maximum calendar-day offset allowed from target date
    #[arg(long = "max-date-diff-days", value_name = "DAYS")]
    pub max_date_diff_days: Option<u32>,

    /// Ancestor zoom fallback depth (0..=8; typical 0..2)
    #[arg(long = "fallback-levels", default_value_t = 0, value_name = "N")]
    pub fallback_levels: u8,

    /// Tile budget guardrail (default: 5000; 0 = unlimited)
    #[arg(long = "max-tiles", default_value_t = 5000, value_name = "N")]
    pub max_tiles: usize,

    /// Output directory for dumped JPEG tiles
    #[arg(short = 'o', long = "output", value_name = "DIR")]
    pub output: PathBuf,

    /// Imagery source: google (default) or wayback
    #[arg(long = "source", value_enum, default_value_t = CliSource::Google)]
    pub source: CliSource,

    /// Relative filename template (placeholders: {z},{col},{row},{path},{date},{epoch},{provider})
    #[arg(
        long = "format-template",
        default_value = "{z}/{col}/{row}.jpg",
        value_name = "TEMPLATE"
    )]
    pub format_template: String,

    /// Skip writing manifest.json in output directory
    #[arg(long = "no-manifest", default_value_t = false)]
    pub no_manifest: bool,
}

#[derive(Debug, Args)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub action: CacheSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum CacheSubcommand {
    /// Show L1/L2/L3 cache statistics
    Stats,
    /// Prune persistent cache entries down to --max-gb
    Prune(CachePruneArgs),
    /// Clear cached entries for a given scope
    Clear(CacheClearArgs),
}

#[derive(Debug, Args)]
pub struct CachePruneArgs {
    /// Target maximum persistent cache size in GiB
    #[arg(long = "max-gb", value_name = "F64")]
    pub max_gb: f64,
}

#[derive(Debug, Args)]
pub struct CacheClearArgs {
    /// Cache scope to clear: all, meta, tiles (also dbroot, packets, negative)
    #[arg(long = "scope", value_enum)]
    pub scope: CliCacheClearScope,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Bind interface IP address (default: 127.0.0.1)
    #[arg(long = "host", default_value = "127.0.0.1", value_name = "IP")]
    pub host: String,

    /// Bind TCP port (default: 0 for OS-assigned ephemeral port)
    #[arg(long = "port", default_value_t = 0, value_name = "PORT")]
    pub port: u16,

    /// Explicit authentication token (if omitted and --no-auth is false, a random 32-char hex token is generated)
    #[arg(long = "token", value_name = "TOKEN")]
    pub token: Option<String>,

    /// Disable local authentication token check (loopback hosts only unless --allow-insecure-remote is set)
    #[arg(long = "no-auth", default_value_t = false)]
    pub no_auth: bool,

    /// Explicitly allow combining --no-auth with a non-loopback --host (exposes file export and proxy config endpoints)
    #[arg(long = "allow-insecure-remote", default_value_t = false)]
    pub allow_insecure_remote: bool,

    /// Exit cleanly as soon as stdin reaches EOF (prevents zombie processes when parent QGIS exits/crashes)
    #[arg(long = "watch-stdin", default_value_t = false)]
    pub watch_stdin: bool,

    /// In-memory rendered XYZ tile L1 cache budget in MiB (default: 256)
    #[arg(long = "l1-rendered-mb", default_value_t = 256, value_name = "MB")]
    pub l1_rendered_mb: u64,

    /// In-memory decoded 256x256 RGB tile L1 cache budget in MiB (default: 96)
    #[arg(long = "l1-decoded-mb", default_value_t = 96, value_name = "MB")]
    pub l1_decoded_mb: u64,

    /// Default TurboJPEG SIMD encoding quality for opaque tiles (40..=100, default: 88)
    #[arg(long = "tile-quality", default_value_t = 88, value_name = "Q")]
    pub tile_quality: u8,

    /// Skip background dbRoot.v5 and Esri Wayback catalog pre-warming on startup
    #[arg(long = "no-prewarm", default_value_t = false)]
    pub no_prewarm: bool,
}
