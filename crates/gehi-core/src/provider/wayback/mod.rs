mod client;
mod geotiff;
mod grid;
mod math;
mod ops;
mod writer;

pub use client::{WaybackClient, parse_wayback_config_json};
pub use math::{
    aoi_to_xyz_tiles, epsg3857_to_lon_lat, lon_lat_to_epsg3857, lon_lat_to_xyz,
    xyz_to_epsg3857_bounds, xyz_to_wgs84_bounds,
};
pub use writer::write_wayback_geotiff;

use crate::engine::DateMatchPolicy;
use crate::error::{GehiError, Result};
use crate::raster::{
    BigTiffMode, Compression, DEFAULT_MAX_RASTER_BYTES, EPSG_4326_GEO_KEY_DIRECTORY,
};
use crate::tile::{BBox, PackedDate};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Canonical Esri World Imagery Wayback catalog JSON endpoint.
pub const WAYBACK_CONFIG_URL: &str =
    "https://s3-us-west-2.amazonaws.com/config.maptiles.arcgis.com/waybackconfig.json";

/// Canonical Esri World Imagery Wayback tilemap change-detection base endpoint.
pub const WAYBACK_TILEMAP_BASE_URL: &str =
    "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap";

/// Maximum supported Web Mercator zoom level for Esri World Imagery Wayback.
pub const WAYBACK_MAX_ZOOM: u8 = 23;

/// WGS84 equatorial radius in meters used by EPSG:3857 (Pseudo-Mercator).
pub const WEB_MERCATOR_RADIUS: f64 = 6_378_137.0;

/// Half the Web Mercator world extent in meters (`PI * 6_378_137.0`).
pub const WEB_MERCATOR_HALF_WORLD: f64 = std::f64::consts::PI * WEB_MERCATOR_RADIUS;

/// Full Web Mercator world extent in meters (`2 * PI * 6_378_137.0`).
pub const WEB_MERCATOR_WORLD_SPAN: f64 = 2.0 * WEB_MERCATOR_HALF_WORLD;

/// Maximum latitude representable in Web Mercator (`atan(sinh(PI))` in degrees).
pub const WEB_MERCATOR_MAX_LAT: f64 = 85.051_128_779_806_59;

/// Exact GeoKeyDirectoryTag values for EPSG:3857 (WGS 84 / Pseudo-Mercator, PixelIsArea, meters):
/// - Header: `[1, 1, 0, 4]` (version 1.1.0, 4 keys)
/// - `GTModelTypeGeoKey (1024) = 1` (`ModelTypeProjected`)
/// - `GTRasterTypeGeoKey (1025) = 1` (`RasterPixelIsArea`)
/// - `ProjectedCSTypeGeoKey (3072) = 3857` (`EPSG:3857`)
/// - `ProjLinearUnitsGeoKey (3076) = 9001` (`Linear_Meter`)
pub const EPSG_3857_GEO_KEY_DIRECTORY: [u16; 20] = [
    1, 1, 0, 4, // header
    1024, 0, 1, 1, // GTModelTypeGeoKey = ModelTypeProjected
    1025, 0, 1, 1, // GTRasterTypeGeoKey = RasterPixelIsArea
    3072, 0, 1, 3857, // ProjectedCSTypeGeoKey = EPSG:3857
    3076, 0, 1, 9001, // ProjLinearUnitsGeoKey = Linear_Meter
];

pub(super) const WAYBACK_CONFIG_CACHE_KEY: &str = "wayback:config";
pub(super) const MAX_ENUMERATED_WAYBACK_TILES: u64 = 5_000_000;
pub(super) const DEFAULT_DEFLATE_LEVEL: u32 = 2;
pub(super) const MAX_AOI_SAMPLE_TILES: usize = 9;
pub(super) const MAX_CONCURRENT_TILEMAP_PROBES: usize = 16;
pub(super) const PARALLEL_SKIP_CHAIN_MIN_RELEASES: usize = 9;
pub(super) const PARALLEL_SKIP_CHAIN_MAX_SEGMENTS: usize = 6;
pub(super) const MAX_TILEMAP_BLOCK_DIM: u32 = 32;
pub(super) const MAX_AOI_TILEMAP_BLOCKS: usize = 4;
pub(super) const ARCGIS_BUNDLE_SIZE: u32 = 128;

/// Supported GeoTIFF coordinate reference systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GeoCrs {
    Epsg4326,
    Epsg3857,
}

impl GeoCrs {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Epsg4326 => "EPSG:4326",
            Self::Epsg3857 => "EPSG:3857",
        }
    }

    pub const fn geo_key_directory(self) -> &'static [u16; 20] {
        match self {
            Self::Epsg4326 => &EPSG_4326_GEO_KEY_DIRECTORY,
            Self::Epsg3857 => &EPSG_3857_GEO_KEY_DIRECTORY,
        }
    }
}

/// Release/date query specification shared across Wayback interactive tile, plan, identify,
/// patch, and QA inspection methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WaybackTileQuery {
    pub release_num: Option<u32>,
    pub target_date: Option<PackedDate>,
    pub match_policy: DateMatchPolicy,
    pub max_date_diff_days: Option<u32>,
}

/// Metadata for a single Esri World Imagery Wayback release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaybackRelease {
    pub release_num: u32,
    pub release_date: PackedDate,
    pub item_title: String,
    pub tile_url_template: String,
    pub metadata_url: Option<String>,
}

impl WaybackRelease {
    /// Expands `tile_url_template` for a specific Web Mercator `tile`.
    ///
    /// Supports both Esri `{level}/{row}/{col}` and XYZ `{z}/{y}/{x}` placeholders.
    pub fn tile_url(&self, tile: WaybackTile) -> String {
        let z_s = tile.z.to_string();
        let y_s = tile.y.to_string();
        let x_s = tile.x.to_string();
        self.tile_url_template
            .replace("{level}", &z_s)
            .replace("{row}", &y_s)
            .replace("{col}", &x_s)
            .replace("{z}", &z_s)
            .replace("{y}", &y_s)
            .replace("{x}", &x_s)
    }
}

/// A Web Mercator (`EPSG:3857`) XYZ tile coordinate (`y` increases southward).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WaybackTile {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl WaybackTile {
    pub fn new(z: u8, x: u32, y: u32) -> Result<Self> {
        if z > WAYBACK_MAX_ZOOM {
            return Err(GehiError::invalid_input(format!(
                "Wayback zoom level {z} exceeds WAYBACK_MAX_ZOOM ({WAYBACK_MAX_ZOOM})"
            )));
        }
        let limit = 1u64 << z;
        if u64::from(x) >= limit || u64::from(y) >= limit {
            return Err(GehiError::invalid_input(format!(
                "Wayback tile ({z}/{x}/{y}) out of bounds (0..{})",
                limit - 1
            )));
        }
        Ok(Self { z, x, y })
    }

    pub fn from_lon_lat(lon: f64, lat: f64, z: u8) -> Result<Self> {
        lon_lat_to_xyz(lon, lat, z)
    }

    pub fn epsg3857_bounds(self) -> (f64, f64, f64, f64) {
        xyz_to_epsg3857_bounds(self)
    }

    pub fn wgs84_bounds(self) -> BBox {
        xyz_to_wgs84_bounds(self)
    }
}

/// Real satellite acquisition metadata queried from a Wayback release's `metadataLayerUrl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaybackPointMetadata {
    /// Actual satellite capture date (`SRC_DATE` / `SRC_DATE2`), distinct from Wayback release date.
    pub capture_date: Option<String>,
    /// Imagery product / provider / sensor label (e.g. `"Vantor / Vivid Advanced (LG06)"`).
    pub provider: Option<String>,
    /// Native sensor ground resolution in meters (`SRC_RES`).
    pub resolution_m: Option<f64>,
    /// Horizontal positional accuracy in meters (`SRC_ACC`).
    pub accuracy_m: Option<f64>,
}

/// Per-release availability summary over an AOI from deduplicated `tilemap` change-detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaybackDateCoverage {
    pub release_num: u32,
    pub release_date: PackedDate,
    pub item_title: String,
    pub sampled_tiles: usize,
    pub changed_tiles: usize,
    pub coverage_ratio: f64,
}

/// Options for [`WaybackClient::download_geotiff_with_options`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaybackDownloadOptions {
    pub compression: Compression,
    /// When `true` (default) and no pixel-modifying options (`alpha`, `clip_aoi`, `preview_png`,
    /// `target_crs`) are active, writes raw validated 256×256 JPEG tiles directly into a
    /// tile-aligned native `EPSG:3857` GeoTIFF with zero decode and zero re-encoding.
    pub jpeg_passthrough: bool,
    pub alpha: bool,
    pub clip_aoi: bool,
    pub bigtiff: BigTiffMode,
    pub world_file: bool,
    pub preview_png: Option<PathBuf>,
    pub preview_max_edge: u32,
    pub write_provenance: bool,
    pub provenance_path: Option<PathBuf>,
    pub target_crs: Option<String>,
    pub gdalwarp_bin: Option<PathBuf>,
    pub max_raster_bytes: u64,
    pub overwrite: bool,
}

impl Default for WaybackDownloadOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Deflate,
            jpeg_passthrough: true,
            alpha: false,
            clip_aoi: false,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
            preview_png: None,
            preview_max_edge: 1024,
            write_provenance: false,
            provenance_path: None,
            target_crs: None,
            gdalwarp_bin: None,
            max_raster_bytes: DEFAULT_MAX_RASTER_BYTES,
            overwrite: false,
        }
    }
}

/// Zero-tile-HTTP dry-run plan returned by [`WaybackClient::plan_download`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaybackPlanReport {
    pub source: String,
    pub zoom: u8,
    pub release_num: u32,
    pub release_date: String,
    pub item_title: String,
    pub target_date: Option<String>,
    pub match_policy: DateMatchPolicy,
    pub total_tiles: usize,
    pub cached_tiles: usize,
    pub network_tiles: usize,
    pub estimated_bytes: u64,
    pub raster_width: u32,
    pub raster_height: u32,
    pub pixel_size_m: f64,
    pub bounds: BBox,
    pub bounds_wgs84: BBox,
    pub crs: String,
    pub budget_exceeded: bool,
    pub max_tiles: Option<usize>,
    pub recommended_zoom: Option<u8>,
}

/// In-memory composited native `EPSG:3857` raster returned by [`WaybackClient::read_array`].
#[derive(Debug, Clone)]
pub struct WaybackRasterBuffer {
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub data: Vec<u8>,
    pub geotransform: [f64; 6],
    pub bounds: BBox,
    pub crs: String,
    pub release_num: u32,
    pub release_date: String,
    pub total_tiles: usize,
    pub resolved_tiles: usize,
    pub missing_tiles: usize,
}

/// Summary report returned after atomically writing a native `EPSG:3857` (or reprojected) Wayback GeoTIFF.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaybackDownloadReport {
    pub path: PathBuf,
    pub release_num: u32,
    pub release_date: PackedDate,
    pub item_title: String,
    pub zoom: u8,
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub tiles_written: usize,
    pub bytes_written: u64,
    pub geotransform: [f64; 6],
    pub crs: String,
    #[serde(default)]
    pub effective_compression: String,
    #[serde(default)]
    pub grid_snapped_to_tiles: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_file_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_png_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_path: Option<PathBuf>,
}

/// Selects the best matching [`WaybackRelease`] according to `target_date`, `policy`, and
/// optional `max_date_diff_days` tolerance.
///
/// - When `target_date` is `None`, returns the first (latest) release in `releases`.
/// - Uses exact calendar-day differences via `chrono::NaiveDate`.
/// - On `DateMatchPolicy::Closest` ties between equally distant earlier and later releases,
///   prefers the earlier-or-equal release (consistent with Keyhole resolution), then highest
///   `release_num`.
pub fn select_wayback_release(
    releases: &[WaybackRelease],
    target_date: Option<PackedDate>,
    policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
) -> Result<&WaybackRelease> {
    if releases.is_empty() {
        return Err(GehiError::no_data("No Esri Wayback releases available"));
    }
    let Some(target) = target_date else {
        return Ok(&releases[0]);
    };

    let target_naive = target.to_naive_date().ok_or_else(|| {
        GehiError::invalid_input(format!("Invalid target date: {}", target.to_iso()))
    })?;

    let signed_diff_days = |d: PackedDate| -> i64 {
        match d.to_naive_date() {
            Some(nd) => nd.signed_duration_since(target_naive).num_days(),
            None => i64::MAX / 2,
        }
    };

    let within_diff = |d: PackedDate| -> bool {
        match max_date_diff_days {
            Some(max_d) => signed_diff_days(d).unsigned_abs() <= u64::from(max_d),
            None => true,
        }
    };

    let matched = match policy {
        DateMatchPolicy::Exact => releases
            .iter()
            .filter(|r| r.release_date == target)
            .max_by_key(|r| r.release_num),
        DateMatchPolicy::OnOrBefore => releases
            .iter()
            .filter(|r| r.release_date <= target && within_diff(r.release_date))
            .max_by_key(|r| (r.release_date, r.release_num)),
        DateMatchPolicy::OnOrAfter => releases
            .iter()
            .filter(|r| r.release_date >= target && within_diff(r.release_date))
            .min_by_key(|r| (r.release_date, std::cmp::Reverse(r.release_num))),
        DateMatchPolicy::Closest => releases
            .iter()
            .filter(|r| within_diff(r.release_date))
            .min_by_key(|r| {
                let delta = signed_diff_days(r.release_date);
                (
                    delta.unsigned_abs(),
                    delta > 0,
                    std::cmp::Reverse(r.release_num),
                )
            }),
    };

    matched.ok_or_else(|| {
        GehiError::no_data(format!(
            "No Esri Wayback release matched date {} with policy {:?}",
            target.to_iso(),
            policy
        ))
    })
}
