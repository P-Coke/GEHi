//! Engine, egress pool, and operation configuration types.

use crate::cache::CacheConfig;
use crate::egress::{AimdConfig, EgressConfig};
use crate::error::{GehiError, Result};
use crate::raster::{BigTiffMode, Compression, DEFAULT_MAX_RASTER_BYTES, ResampleMode};
use crate::tile::PackedDate;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Top-level configuration for [`crate::engine::GehiEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// 3-tier cache settings (`CacheMode::MetaOnly` by default — L3 `tiles.sqlite` is OFF).
    pub cache: CacheConfig,
    /// Configured HTTP/2 egress slots (defaults to 1 direct/system-proxy slot).
    pub egresses: Vec<EgressConfig>,
    /// Per-request HTTP timeout in seconds.
    pub timeout_secs: u64,
    /// Maximum retry attempts across egress slots per HTTP request.
    pub max_retries: usize,
    /// Default guardrail limiting tiles per download/query (`Some(5000)` by default).
    pub default_max_tiles: Option<usize>,
    /// Maximum in-memory raster / preview / stripe buffer allocation in bytes (default `512 MiB`).
    #[serde(default = "default_max_raster_bytes")]
    pub max_raster_bytes: u64,
    /// Optional explicit path to `gdalwarp` binary for non-EPSG:4326 reprojection.
    pub gdalwarp_bin: Option<PathBuf>,
    /// Allows non-Google hosts in `EgressPool` (ONLY for tests/local mock servers; `false` by default).
    pub allow_custom_hosts: bool,
    /// Replaces Google Earth base origin with a local mock server URL (ONLY valid when `allow_custom_hosts == true`).
    pub base_url_override: Option<String>,
    /// Disables automatic OS/environment proxy detection for direct egresses (`false` by default).
    pub disable_system_proxy: bool,
    /// Optional AIMD controller overrides (primarily for tuning/testing).
    pub aimd_overrides: Option<AimdConfig>,
    /// Optional in-memory decoded 256×256 RGB tile cache budget in MiB (`0` disables it;
    /// recommended `64..=128` MiB for interactive tile serving so adjacent XYZ rows share decoded pixels).
    #[serde(default)]
    pub l1_decoded_tile_mb: u64,
}

const fn default_max_raster_bytes() -> u64 {
    DEFAULT_MAX_RASTER_BYTES
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            cache: CacheConfig::default(), // CacheMode::MetaOnly, l1_packet_mb=128, l1_tile_mb=64
            egresses: vec![EgressConfig::default()],
            timeout_secs: 30,
            max_retries: 3,
            default_max_tiles: Some(5000),
            max_raster_bytes: DEFAULT_MAX_RASTER_BYTES,
            gdalwarp_bin: None,
            allow_custom_hosts: false,
            base_url_override: None,
            disable_system_proxy: false,
            aimd_overrides: None,
            l1_decoded_tile_mb: 0,
        }
    }
}

/// Multi-proxy / multi-egress pool configuration loadable from plain-text, JSON, or TOML files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EgressPoolConfig {
    /// Configured egress entries (direct or proxy).
    #[serde(default)]
    pub egresses: Vec<EgressConfig>,
    /// When `true`, prepends a direct (non-proxied) egress slot if one is not already present.
    #[serde(default)]
    pub include_direct: bool,
}

impl Default for EgressPoolConfig {
    fn default() -> Self {
        Self {
            egresses: Vec::new(),
            include_direct: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct StructuredEgressEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, alias = "proxy", alias = "url")]
    proxy_url: Option<String>,
    #[serde(default)]
    connections: Option<usize>,
    #[serde(default)]
    min_concurrency: Option<usize>,
    #[serde(default)]
    initial_concurrency: Option<usize>,
    #[serde(default)]
    max_concurrency: Option<usize>,
    #[serde(default)]
    max_rps: Option<f64>,
}

impl StructuredEgressEntry {
    fn into_egress_config(self, idx: usize) -> EgressConfig {
        let base = EgressConfig::default();
        let name = self.name.unwrap_or_else(|| {
            if self.proxy_url.is_some() {
                format!("proxy-{}", idx + 1)
            } else {
                "direct".to_owned()
            }
        });
        EgressConfig {
            name,
            proxy_url: self.proxy_url,
            connections: self.connections.unwrap_or(base.connections),
            min_concurrency: self.min_concurrency.unwrap_or(base.min_concurrency),
            initial_concurrency: self.initial_concurrency.unwrap_or(base.initial_concurrency),
            max_concurrency: self.max_concurrency.unwrap_or(base.max_concurrency),
            max_rps: self.max_rps,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct StructuredPoolDoc {
    #[serde(default)]
    include_direct: bool,
    #[serde(default, alias = "proxies")]
    egresses: Vec<StructuredEgressEntry>,
}

impl EgressPoolConfig {
    /// Loads a multi-proxy configuration from `path`.
    ///
    /// Supports:
    /// - **JSON**: either `{ "include_direct": bool, "egresses": [...] }` or a bare `[...]` array
    ///   of structured egress objects / proxy URL strings.
    /// - **TOML**: `include_direct = true` + `[[egresses]]` tables.
    /// - **Plain text**: one proxy URL per line (`#` comments and blank lines ignored; `"direct"`
    ///   enables `include_direct`).
    pub fn from_proxy_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|e| {
            GehiError::io(format!(
                "Failed to read proxy config file '{}': {e}",
                path.display()
            ))
        })?;
        Self::from_proxy_str(&raw, path.extension().and_then(|e| e.to_str()))
    }

    /// Parses a proxy configuration string with optional format hint (`"json"`, `"toml"`, `"txt"`).
    pub fn from_proxy_str(raw: &str, ext_hint: Option<&str>) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(GehiError::invalid_input(
                "Proxy config file is empty; expected at least one proxy URL or egress entry",
            ));
        }

        let ext = ext_hint.map(|s| s.to_ascii_lowercase());
        let is_json =
            ext.as_deref() == Some("json") || trimmed.starts_with('{') || trimmed.starts_with('[');
        if is_json {
            return Self::parse_json(trimmed);
        }

        let is_toml = ext.as_deref() == Some("toml")
            || trimmed.contains("[[egresses]]")
            || trimmed.contains("[[proxies]]")
            || trimmed.starts_with("include_direct");
        if is_toml {
            return Self::parse_toml(trimmed);
        }

        Self::parse_plaintext(trimmed)
    }

    fn parse_json(raw: &str) -> Result<Self> {
        if raw.starts_with('[') {
            if let Ok(urls) = serde_json::from_str::<Vec<String>>(raw) {
                return Self::from_url_list(&urls);
            }
            let entries: Vec<StructuredEgressEntry> = serde_json::from_str(raw)
                .map_err(|e| GehiError::invalid_input(format!("Invalid JSON egress array: {e}")))?;
            let egresses = entries
                .into_iter()
                .enumerate()
                .map(|(i, e)| e.into_egress_config(i))
                .collect();
            return Ok(Self {
                egresses,
                include_direct: false,
            });
        }

        let doc: StructuredPoolDoc = serde_json::from_str(raw).map_err(|e| {
            GehiError::invalid_input(format!("Invalid JSON proxy pool config: {e}"))
        })?;
        let egresses = doc
            .egresses
            .into_iter()
            .enumerate()
            .map(|(i, e)| e.into_egress_config(i))
            .collect();
        Ok(Self {
            egresses,
            include_direct: doc.include_direct,
        })
    }

    fn parse_toml(raw: &str) -> Result<Self> {
        let doc: StructuredPoolDoc = toml::from_str(raw).map_err(|e| {
            GehiError::invalid_input(format!("Invalid TOML proxy pool config: {e}"))
        })?;
        let egresses = doc
            .egresses
            .into_iter()
            .enumerate()
            .map(|(i, e)| e.into_egress_config(i))
            .collect();
        Ok(Self {
            egresses,
            include_direct: doc.include_direct,
        })
    }

    fn parse_plaintext(raw: &str) -> Result<Self> {
        let mut urls = Vec::new();
        for line in raw.lines() {
            let clean = line.split('#').next().unwrap_or("").trim();
            if !clean.is_empty() {
                urls.push(clean.to_owned());
            }
        }
        Self::from_url_list(&urls)
    }

    fn from_url_list(urls: &[String]) -> Result<Self> {
        let mut egresses = Vec::new();
        let mut include_direct = false;
        let mut proxy_idx = 0usize;
        for raw in urls {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("direct") {
                include_direct = true;
                continue;
            }
            proxy_idx += 1;
            egresses.push(EgressConfig::with_proxy(
                format!("proxy-{proxy_idx}"),
                trimmed.to_owned(),
            ));
        }
        if egresses.is_empty() && !include_direct {
            return Err(GehiError::invalid_input(
                "Proxy config contained no valid proxy URLs or egress entries",
            ));
        }
        Ok(Self {
            egresses,
            include_direct,
        })
    }

    /// Resolves this pool configuration into the final `Vec<EgressConfig>` ready for `EngineConfig`.
    pub fn into_egresses(&self) -> Vec<EgressConfig> {
        let mut out = Vec::with_capacity(self.egresses.len() + usize::from(self.include_direct));
        let has_direct = self.egresses.iter().any(|e| e.proxy_url.is_none());
        if self.include_direct && !has_direct {
            out.push(EgressConfig::direct());
        }
        out.extend(self.egresses.iter().cloned());
        if out.is_empty() {
            out.push(EgressConfig::direct());
        }
        out
    }
}

/// Imagery source selector for catalog and multi-source workflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImagerySource {
    #[default]
    GoogleEarth,
    EsriWayback,
    All,
}

impl ImagerySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GoogleEarth => "google_earth",
            Self::EsriWayback => "esri_wayback",
            Self::All => "all",
        }
    }

    /// Parses canonical source strings (`google`, `ge`, `google_earth`, `wayback`, `esri`,
    /// `esri_wayback`, `all`, `both`) strictly rejecting unknown values.
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "google" | "ge" | "google_earth" => Ok(Self::GoogleEarth),
            "wayback" | "esri" | "esri_wayback" => Ok(Self::EsriWayback),
            "all" | "both" => Ok(Self::All),
            other => Err(GehiError::invalid_input(format!(
                "Unknown imagery source '{other}'; expected one of: google, wayback, all"
            ))),
        }
    }
}

impl std::str::FromStr for ImagerySource {
    type Err = GehiError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse_str(s)
    }
}

/// Date matching strategy when resolving dated imagery for a target date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DateMatchPolicy {
    /// Match only imagery captured on the exact target date.
    Exact,
    /// Match the newest imagery captured on or before the target date (alias: `closest_before`).
    #[default]
    #[serde(alias = "closest_before")]
    OnOrBefore,
    /// Match imagery closest in calendar days to the target date (ties prefer on-or-before).
    Closest,
    /// Match the oldest imagery captured on or after the target date (alias: `closest_after`).
    #[serde(alias = "closest_after")]
    OnOrAfter,
}

impl DateMatchPolicy {
    /// Alias matching `OnOrBefore`.
    pub const CLOSEST_BEFORE: Self = Self::OnOrBefore;
    /// Alias matching `OnOrAfter`.
    pub const CLOSEST_AFTER: Self = Self::OnOrAfter;

    /// Parses a policy string (`exact`, `on_or_before`, `closest_before`, `closest`, `on_or_after`, `closest_after`).
    pub fn parse_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "exact" => Ok(Self::Exact),
            "on_or_before" | "closest_before" | "before" => Ok(Self::OnOrBefore),
            "closest" | "nearest" => Ok(Self::Closest),
            "on_or_after" | "closest_after" | "after" => Ok(Self::OnOrAfter),
            other => Err(GehiError::invalid_input(format!(
                "Unknown date match policy '{other}'; expected one of: exact, on_or_before (closest_before), closest, on_or_after (closest_after)"
            ))),
        }
    }
}

/// Options for [`crate::engine::GehiEngine::query_availability`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AvailabilityOptions {
    /// Ancestor zoom levels to search when target zoom has no dated imagery (while `level >= 2`).
    pub fallback_levels: u8,
    /// When `true`, includes a GeoJSON `FeatureCollection` of tile footprints and available dates.
    pub include_geojson: bool,
    /// Optional inclusive start date filter.
    pub start_date: Option<PackedDate>,
    /// Optional inclusive end date filter.
    pub end_date: Option<PackedDate>,
}

/// Options for [`crate::engine::GehiEngine::resolve_tiles`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveOptions {
    /// Target imagery date (`None` selects the latest available imagery per tile).
    pub target_date: Option<PackedDate>,
    /// Date selection policy when `target_date` is `Some`.
    pub match_policy: DateMatchPolicy,
    /// Optional maximum calendar-day distance from `target_date`.
    pub max_date_diff_days: Option<u32>,
    /// Maximum ancestor zoom levels to fall back when target zoom lacks matching imagery (0..=8).
    pub fallback_levels: u8,
    /// Optional maximum tile guardrail override.
    pub max_tiles: Option<usize>,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            target_date: None,
            match_policy: DateMatchPolicy::OnOrBefore,
            max_date_diff_days: None,
            fallback_levels: 0,
            max_tiles: None,
        }
    }
}

impl ResolveOptions {
    pub fn for_date(date: PackedDate) -> Self {
        Self {
            target_date: Some(date),
            ..Self::default()
        }
    }
}

/// Options for [`crate::engine::GehiEngine::plan_download`],
/// [`crate::engine::GehiEngine::download_geotiff`],
/// and [`crate::engine::GehiEngine::fetch_raster_buffer`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadOptions {
    /// Target imagery date (`None` selects the latest available imagery per tile).
    pub target_date: Option<PackedDate>,
    /// Date selection policy when `target_date` is `Some`.
    pub match_policy: DateMatchPolicy,
    /// Optional maximum calendar-day distance from `target_date`.
    pub max_date_diff_days: Option<u32>,
    /// Maximum ancestor zoom levels to fall back when target zoom lacks matching imagery (0..=8).
    pub fallback_levels: u8,
    /// Resampling filter when cropping & upscaling parent fallback tiles.
    pub resample_mode: ResampleMode,
    /// GeoTIFF block compression method.
    pub compression: Compression,
    /// When `true` (default) and compatible (no alpha, no AOI clip, no parent fallback,
    /// no preview PNG, native EPSG:4326), snaps the grid to 256px Keyhole tile boundaries and
    /// streams validated raw Keyhole JPEG bytes directly into GeoTIFF blocks with zero decode
    /// and zero re-encode. Automatically falls back to `compression` (default `Deflate`) when
    /// any pixel-modifying option or parent fallback is active.
    #[serde(default = "default_jpeg_passthrough")]
    pub jpeg_passthrough: bool,
    /// Emit 4-band RGBA with alpha mask (`true`) or 3-band RGB (`false`, default).
    pub alpha: bool,
    /// When `aoi` is a polygon geometry, zero/mask pixels outside the polygon (`false` by default).
    pub clip_to_aoi: bool,
    /// Classic TIFF vs BigTIFF policy.
    pub bigtiff: BigTiffMode,
    /// Write a sibling `.tfw` world file alongside the GeoTIFF.
    pub world_file: bool,
    /// Optional path to write a downsampled PNG preview image.
    pub preview_png: Option<PathBuf>,
    /// Maximum longest-edge pixel dimension for `preview_png` (default `1024`).
    pub preview_max_edge: u32,
    /// When `true`, writes a `.provenance.json` sidecar (uses `provenance_path` or `<out>.provenance.json`).
    pub write_provenance: bool,
    /// Explicit destination path for the provenance JSON report.
    pub provenance_path: Option<PathBuf>,
    /// Optional output CRS (e.g. `"EPSG:3857"`). Reprojects via `gdalwarp` when set and not `EPSG:4326`.
    pub target_crs: Option<String>,
    /// Maximum tile budget override (`None` falls back to `EngineConfig::default_max_tiles`).
    pub max_tiles: Option<usize>,
    /// Disables the `max_tiles` guardrail when explicitly set to `true`.
    pub force_no_limit: bool,
    /// Whether existing output files (`out_path`, `.tfw`, `preview_png`, `.provenance.json`) may be overwritten (`false` by default).
    #[serde(default)]
    pub overwrite: bool,
    /// Optional per-download override for `EngineConfig::max_raster_bytes`.
    #[serde(default)]
    pub max_raster_bytes: Option<u64>,
}

const fn default_jpeg_passthrough() -> bool {
    true
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            target_date: None,
            match_policy: DateMatchPolicy::OnOrBefore,
            max_date_diff_days: None,
            fallback_levels: 0,
            resample_mode: ResampleMode::Nearest,
            compression: Compression::Deflate,
            jpeg_passthrough: true,
            alpha: false,
            clip_to_aoi: false,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
            preview_png: None,
            preview_max_edge: 1024,
            write_provenance: false,
            provenance_path: None,
            target_crs: None,
            max_tiles: None,
            force_no_limit: false,
            overwrite: false,
            max_raster_bytes: None,
        }
    }
}

impl DownloadOptions {
    pub fn for_date(date: PackedDate) -> Self {
        Self {
            target_date: Some(date),
            ..Self::default()
        }
    }
}

/// Options for [`crate::engine::GehiEngine::dump_tiles`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DumpOptions {
    pub target_date: Option<PackedDate>,
    pub match_policy: DateMatchPolicy,
    pub max_date_diff_days: Option<u32>,
    pub fallback_levels: u8,
    pub max_tiles: Option<usize>,
    pub force_no_limit: bool,
    pub write_manifest: bool,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self {
            target_date: None,
            match_policy: DateMatchPolicy::OnOrBefore,
            max_date_diff_days: None,
            fallback_levels: 0,
            max_tiles: None,
            force_no_limit: false,
            write_manifest: true,
        }
    }
}

impl DumpOptions {
    pub fn for_date(date: PackedDate) -> Self {
        Self {
            target_date: Some(date),
            ..Self::default()
        }
    }
}
