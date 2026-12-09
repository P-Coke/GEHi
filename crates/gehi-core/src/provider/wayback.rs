use crate::cache::CacheManager;
use crate::egress::{EgressPool, FetchOutcome};
use crate::error::{GehiError, Result};
use crate::raster::{
    Compression, EPSG_4326_GEO_KEY_DIRECTORY, RgbTile, TAG_GEO_KEY_DIRECTORY,
    TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT, TILE_SIZE, validate_and_decode_jpeg,
    validate_jpeg_bytes,
};
use crate::tile::{Aoi, BBox, PackedDate};
use geo::Intersects;
use geo_types::{Coord, Rect};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor, Tag,
    TagValue,
};
use tiff_writer::{ImageBuilder, JpegOptions, TiffVariant, TiffWriter, WriteOptions};
use tokio::sync::Semaphore;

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

const WAYBACK_CONFIG_CACHE_KEY: &str = "wayback:config";
const MAX_ENUMERATED_WAYBACK_TILES: u64 = 5_000_000;
const DEFAULT_DEFLATE_LEVEL: u32 = 2;
const MAX_AOI_SAMPLE_TILES: usize = 9;
const MAX_CONCURRENT_TILEMAP_PROBES: usize = 4;
const PARALLEL_SKIP_CHAIN_MIN_RELEASES: usize = 9;
const PARALLEL_SKIP_CHAIN_MAX_SEGMENTS: usize = 6;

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

/// Summary report returned after atomically writing a native `EPSG:3857` Wayback GeoTIFF.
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
}

/// Projects WGS84 `(lon, lat)` degrees to Web Mercator (`EPSG:3857`) meters `(x, y)`.
pub fn lon_lat_to_epsg3857(lon: f64, lat: f64) -> (f64, f64) {
    let mx = lon * WEB_MERCATOR_HALF_WORLD / 180.0;
    let lat_clamped = lat.clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let my = lat_clamped.to_radians().tan().asinh() * WEB_MERCATOR_RADIUS;
    (mx, my)
}

/// Inverse-projects Web Mercator (`EPSG:3857`) meters `(mx, my)` to WGS84 `(lon, lat)` degrees.
pub fn epsg3857_to_lon_lat(mx: f64, my: f64) -> (f64, f64) {
    let lon = (mx / WEB_MERCATOR_HALF_WORLD) * 180.0;
    let lat = (my / WEB_MERCATOR_RADIUS).sinh().atan().to_degrees();
    (lon, lat)
}

/// Converts geographic `(lon, lat)` in WGS84 degrees to a Web Mercator [`WaybackTile`] at zoom `z`.
pub fn lon_lat_to_xyz(lon: f64, lat: f64, z: u8) -> Result<WaybackTile> {
    if z > WAYBACK_MAX_ZOOM {
        return Err(GehiError::invalid_input(format!(
            "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
        )));
    }
    if !lon.is_finite() || !lat.is_finite() {
        return Err(GehiError::invalid_input(
            "Longitude and latitude must be finite numbers",
        ));
    }
    if lon.abs() > 180.0 {
        return Err(GehiError::invalid_input(format!(
            "Longitude {lon} out of range [-180, 180]"
        )));
    }
    if lat.abs() > 90.0 {
        return Err(GehiError::invalid_input(format!(
            "Latitude {lat} out of range [-90, 90]"
        )));
    }

    let n = (1u64 << z) as f64;
    let max_idx = ((1u64 << z) - 1) as f64;

    let x = (((lon + 180.0) / 360.0) * n).floor().clamp(0.0, max_idx) as u32;
    let lat_rad = lat
        .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT)
        .to_radians();
    let y = ((1.0 - lat_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n)
        .floor()
        .clamp(0.0, max_idx) as u32;

    Ok(WaybackTile { z, x, y })
}

/// Returns the exact Web Mercator (`EPSG:3857`) bounds `(min_x, min_y, max_x, max_y)` in meters
/// for `tile`.
pub fn xyz_to_epsg3857_bounds(tile: WaybackTile) -> (f64, f64, f64, f64) {
    let n = (1u64 << tile.z) as f64;
    let tile_span = WEB_MERCATOR_WORLD_SPAN / n;
    let min_x = -WEB_MERCATOR_HALF_WORLD + (tile.x as f64) * tile_span;
    let max_x = -WEB_MERCATOR_HALF_WORLD + (tile.x as f64 + 1.0) * tile_span;
    let max_y = WEB_MERCATOR_HALF_WORLD - (tile.y as f64) * tile_span;
    let min_y = WEB_MERCATOR_HALF_WORLD - (tile.y as f64 + 1.0) * tile_span;
    (min_x, min_y, max_x, max_y)
}

/// Returns the WGS84 (`EPSG:4326`) geographic bounding box of `tile`.
pub fn xyz_to_wgs84_bounds(tile: WaybackTile) -> BBox {
    let (min_x, min_y, max_x, max_y) = xyz_to_epsg3857_bounds(tile);
    let (west, south) = epsg3857_to_lon_lat(min_x, min_y);
    let (east, north) = epsg3857_to_lon_lat(max_x, max_y);
    BBox {
        west,
        south,
        east,
        north,
    }
}

/// Enumerates all Web Mercator [`WaybackTile`]s at zoom `z` intersecting `aoi`.
///
/// Ordered north-to-south (`y` ascending), west-to-east (`x` ascending).
pub fn aoi_to_xyz_tiles(aoi: &Aoi, z: u8) -> Result<Vec<WaybackTile>> {
    if z > WAYBACK_MAX_ZOOM {
        return Err(GehiError::invalid_input(format!(
            "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
        )));
    }

    let n = (1u64 << z) as f64;
    let max_idx = (1u64 << z) as i64 - 1;

    let mut total_est: u64 = 0;
    let mut ranges = Vec::new();

    for seg in aoi.bounds().split_antimeridian() {
        let x_min = (((seg.west + 180.0) / 360.0) * n)
            .floor()
            .clamp(0.0, max_idx as f64) as i64;
        let x_max = if seg.east > seg.west {
            ((((seg.east + 180.0) / 360.0) * n).ceil() as i64 - 1).clamp(x_min, max_idx)
        } else {
            x_min
        };

        let north_rad = seg
            .north
            .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT)
            .to_radians();
        let south_rad = seg
            .south
            .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT)
            .to_radians();

        let y_top_f = (1.0 - north_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n;
        let y_bot_f = (1.0 - south_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n;

        let y_min = y_top_f.floor().clamp(0.0, max_idx as f64) as i64;
        let y_max = if seg.north > seg.south {
            (y_bot_f.ceil() as i64 - 1).clamp(y_min, max_idx)
        } else {
            y_min
        };

        let cols = (x_max - x_min + 1) as u64;
        let rows = (y_max - y_min + 1) as u64;
        total_est = total_est.saturating_add(cols.saturating_mul(rows));
        ranges.push((x_min as u32, x_max as u32, y_min as u32, y_max as u32));
    }

    if total_est > MAX_ENUMERATED_WAYBACK_TILES {
        return Err(GehiError::budget_exceeded(format!(
            "Wayback AOI covers {total_est} tiles at zoom {z}, exceeding safety limit {MAX_ENUMERATED_WAYBACK_TILES}"
        )));
    }

    let mut tiles = Vec::with_capacity((total_est as usize).min(65_536));
    for (x_min, x_max, y_min, y_max) in ranges {
        for y in y_min..=y_max {
            for x in x_min..=x_max {
                let tile = WaybackTile { z, x, y };
                match aoi {
                    Aoi::BBox(_) => tiles.push(tile),
                    Aoi::Geometry { geom, bbox } => {
                        let tb = xyz_to_wgs84_bounds(tile);
                        if bbox.intersects(&tb) {
                            let rect = Rect::new(
                                Coord {
                                    x: tb.west,
                                    y: tb.south,
                                },
                                Coord {
                                    x: tb.east,
                                    y: tb.north,
                                },
                            );
                            if geom.intersects(&rect) {
                                tiles.push(tile);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(tiles)
}

#[derive(Debug, Deserialize)]
struct RawWaybackEntry {
    #[serde(rename = "itemTitle")]
    item_title: String,
    #[serde(rename = "itemURL")]
    item_url: String,
    #[serde(rename = "metadataLayerUrl", default)]
    metadata_layer_url: Option<String>,
}

/// Normalizes `http://` Esri Wayback URLs to `https://` to avoid HTTP 301 redirects
/// (which `EgressPool` rejects when redirects are disabled), while preserving local loopback
/// `http://127.0.0.1`, `http://localhost`, and `http://[::1]` URLs for mock tests.
fn normalize_wayback_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        let rest = &trimmed[7..];
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let authority_lower = authority.to_ascii_lowercase();
        let is_local = authority_lower == "localhost"
            || authority_lower.starts_with("localhost:")
            || authority_lower == "127.0.0.1"
            || authority_lower.starts_with("127.0.0.1:")
            || authority_lower == "[::1]"
            || authority_lower.starts_with("[::1]:");
        if is_local {
            trimmed.to_string()
        } else {
            format!("https://{rest}")
        }
    } else {
        trimmed.to_string()
    }
}

/// Parses Esri's `waybackconfig.json` payload into a descending-sorted `Vec<WaybackRelease>`.
pub fn parse_wayback_config_json(bytes: &[u8]) -> Result<Vec<WaybackRelease>> {
    let raw_map: HashMap<String, RawWaybackEntry> = serde_json::from_slice(bytes).map_err(|e| {
        GehiError::protocol(format!("Failed to parse Esri waybackconfig.json: {e}"))
    })?;

    let mut releases = Vec::with_capacity(raw_map.len());
    for (key, entry) in raw_map {
        let release_num: u32 = match key.parse() {
            Ok(n) if n > 0 => n,
            _ => continue,
        };
        let release_date = match extract_release_date(&entry.item_title) {
            Some(d) => d,
            None => continue,
        };
        let item_url = normalize_wayback_url(&entry.item_url);
        if item_url.is_empty() {
            continue;
        }
        let metadata_url = entry
            .metadata_layer_url
            .map(|s| normalize_wayback_url(&s))
            .filter(|s| !s.is_empty());

        releases.push(WaybackRelease {
            release_num,
            release_date,
            item_title: entry.item_title,
            tile_url_template: item_url,
            metadata_url,
        });
    }

    if releases.is_empty() {
        return Err(GehiError::protocol(
            "Esri waybackconfig.json contained no valid Wayback releases",
        ));
    }

    // Sort newest first (descending by release_date, then release_num).
    releases.sort_by(|a, b| {
        b.release_date
            .cmp(&a.release_date)
            .then_with(|| b.release_num.cmp(&a.release_num))
    });

    Ok(releases)
}

fn extract_release_date(title: &str) -> Option<PackedDate> {
    let start = title.find("(Wayback ")? + "(Wayback ".len();
    let rest = &title[start..];
    let end = rest.find(')')?;
    let date_str = rest[..end].trim();
    PackedDate::parse_iso(date_str).ok()
}

#[derive(Debug, Deserialize)]
struct TilemapResponse {
    #[serde(default)]
    data: Vec<u8>,
    #[serde(default)]
    select: Vec<u32>,
}

fn eval_tilemap_step(
    index_by_num: &HashMap<u32, usize>,
    idx: usize,
    resp: &TilemapResponse,
) -> (Option<usize>, usize) {
    let has_tile = resp.data.first().copied().unwrap_or(0) == 1;
    if let Some(sel_num) = resp.select.first().copied() {
        let sel_idx_opt = index_by_num.get(&sel_num).copied();
        let discovered = if has_tile { sel_idx_opt } else { None };
        let next_idx = match sel_idx_opt {
            Some(sel_idx) if sel_idx >= idx => sel_idx + 1,
            _ => idx + 1,
        };
        (discovered, next_idx)
    } else {
        let discovered = if has_tile { Some(idx) } else { None };
        (discovered, idx + 1)
    }
}

/// Esri World Imagery Wayback client reusing `gehi-core`'s [`EgressPool`] and [`CacheManager`].
#[derive(Clone)]
pub struct WaybackClient {
    egress: Arc<EgressPool>,
    cache: Arc<CacheManager>,
    config_url: String,
    tilemap_base_url: String,
}

impl WaybackClient {
    /// Creates a production `WaybackClient` targeting the official Esri Wayback endpoints.
    pub fn new(egress: Arc<EgressPool>, cache: Arc<CacheManager>) -> Self {
        Self {
            egress,
            cache,
            config_url: WAYBACK_CONFIG_URL.to_string(),
            tilemap_base_url: WAYBACK_TILEMAP_BASE_URL.to_string(),
        }
    }

    /// Creates a `WaybackClient` with custom config and tilemap base URLs (for local mock testing).
    pub fn with_base_urls(
        egress: Arc<EgressPool>,
        cache: Arc<CacheManager>,
        config_url: impl Into<String>,
        tilemap_base_url: impl Into<String>,
    ) -> Self {
        Self {
            egress,
            cache,
            config_url: config_url.into(),
            tilemap_base_url: tilemap_base_url.into().trim_end_matches('/').to_string(),
        }
    }

    /// Fetches and parses Esri's `waybackconfig.json` release catalog.
    ///
    /// Caches the raw catalog in L1/L2 (`meta.sqlite`) under key `wayback:config` unless
    /// `force_refresh` is `true`.
    pub async fn fetch_releases(&self, force_refresh: bool) -> Result<Vec<WaybackRelease>> {
        if !force_refresh
            && let Some(cached) = self.cache.get_packet(WAYBACK_CONFIG_CACHE_KEY, 0).await?
            && let Ok(releases) = parse_wayback_config_json(&cached)
        {
            return Ok(releases);
        }

        let raw_bytes = match self
            .egress
            .fetch_bytes(&self.config_url, None, false)
            .await?
        {
            FetchOutcome::Bytes { data, .. } => data.to_vec(),
            FetchOutcome::NotFound => {
                return Err(GehiError::no_data(format!(
                    "Wayback catalog not found at {}",
                    self.config_url
                )));
            }
            FetchOutcome::NotModified => {
                if let Some(cached) = self.cache.get_packet(WAYBACK_CONFIG_CACHE_KEY, 0).await? {
                    return parse_wayback_config_json(&cached);
                }
                return Err(GehiError::protocol(
                    "Received HTTP 304 Not Modified for waybackconfig.json without cached entry",
                ));
            }
        };

        let releases = parse_wayback_config_json(&raw_bytes)?;
        self.cache
            .put_packet(WAYBACK_CONFIG_CACHE_KEY, 0, raw_bytes)
            .await?;

        Ok(releases)
    }

    /// Queries Esri's `tilemap` release-chain change-detection API for `(lon, lat)` at zoom `z`,
    /// returning **only** the Wayback releases where imagery actually changed at that tile.
    pub async fn query_local_changes(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
    ) -> Result<Vec<WaybackRelease>> {
        let tile = lon_lat_to_xyz(lon, lat, z)?;
        let releases = self.fetch_releases(false).await?;
        self.query_local_changes_for_tile(&releases, tile).await
    }

    /// Runs Esri's `tilemap` skip-chain walk for a single `WaybackTile`.
    ///
    /// For catalogs with `>= 9` releases, uses a two-round **Parallel Speculative Segment
    /// Skip-Chain** (probing evenly spaced anchors concurrently, then walking the remaining
    /// disjoint segments concurrently) while guaranteeing zero missed change points.
    pub async fn query_local_changes_for_tile(
        &self,
        releases: &[WaybackRelease],
        tile: WaybackTile,
    ) -> Result<Vec<WaybackRelease>> {
        let n = releases.len();
        if n == 0 {
            return Ok(Vec::new());
        }

        let index_by_num: Arc<HashMap<u32, usize>> = Arc::new(
            releases
                .iter()
                .enumerate()
                .map(|(i, r)| (r.release_num, i))
                .collect(),
        );

        let mut discovered_indices = Vec::new();

        if n < PARALLEL_SKIP_CHAIN_MIN_RELEASES {
            discovered_indices = self
                .walk_tilemap_segment(releases, &index_by_num, tile, 0, n)
                .await?;
        } else {
            let num_anchors = (n / 4).clamp(2, PARALLEL_SKIP_CHAIN_MAX_SEGMENTS);
            let anchors: Vec<usize> = (0..num_anchors).map(|i| i * n / num_anchors).collect();

            // Round 1: Probe all evenly spaced anchors concurrently.
            let mut anchor_set = tokio::task::JoinSet::new();
            for (slot, &anchor_idx) in anchors.iter().enumerate() {
                let client = self.clone();
                let release_num = releases[anchor_idx].release_num;
                anchor_set.spawn(async move {
                    let resp = client.fetch_tilemap_entry(release_num, tile).await?;
                    Ok::<(usize, usize, TilemapResponse), GehiError>((slot, anchor_idx, resp))
                });
            }

            let mut anchor_next = vec![0usize; num_anchors];
            while let Some(joined) = anchor_set.join_next().await {
                let (slot, anchor_idx, resp) = joined.map_err(|e| {
                    GehiError::io(format!("Wayback anchor probe task panicked: {e}"))
                })??;
                let (found, next_idx) = eval_tilemap_step(&index_by_num, anchor_idx, &resp);
                if let Some(d_idx) = found {
                    discovered_indices.push(d_idx);
                }
                anchor_next[slot] = next_idx;
            }

            // Partition remaining unexplored indices into disjoint half-open segments
            // `[seg_start, seg_end)`, skipping any segment already covered by an earlier jump.
            let mut segments = Vec::new();
            let mut max_covered = 0usize;
            for slot in 0..num_anchors {
                let seg_end = if slot + 1 < num_anchors {
                    anchors[slot + 1]
                } else {
                    n
                };
                let next_idx = anchor_next[slot];
                let seg_start = next_idx.max(max_covered);
                max_covered = max_covered.max(next_idx);
                if seg_start < seg_end {
                    segments.push((seg_start, seg_end));
                }
            }

            // Round 2: Walk all non-empty segments concurrently.
            if !segments.is_empty() {
                let shared_releases: Arc<[WaybackRelease]> = Arc::from(releases);
                let mut seg_set = tokio::task::JoinSet::new();
                for (seg_start, seg_end) in segments {
                    let client = self.clone();
                    let rels = Arc::clone(&shared_releases);
                    let idx_map = Arc::clone(&index_by_num);
                    seg_set.spawn(async move {
                        client
                            .walk_tilemap_segment(&rels, &idx_map, tile, seg_start, seg_end)
                            .await
                    });
                }

                while let Some(joined) = seg_set.join_next().await {
                    let seg_found = joined.map_err(|e| {
                        GehiError::io(format!("Wayback segment probe task panicked: {e}"))
                    })??;
                    discovered_indices.extend(seg_found);
                }
            }
        }

        let mut seen = HashSet::with_capacity(discovered_indices.len());
        let mut changed = Vec::with_capacity(discovered_indices.len());
        for idx in discovered_indices {
            let rel = &releases[idx];
            if seen.insert(rel.release_num) {
                changed.push(rel.clone());
            }
        }

        changed.sort_by(|a, b| {
            b.release_date
                .cmp(&a.release_date)
                .then_with(|| b.release_num.cmp(&a.release_num))
        });

        Ok(changed)
    }

    async fn walk_tilemap_segment(
        &self,
        releases: &[WaybackRelease],
        index_by_num: &HashMap<u32, usize>,
        tile: WaybackTile,
        seg_start: usize,
        seg_end: usize,
    ) -> Result<Vec<usize>> {
        let mut discovered = Vec::new();
        let mut idx = seg_start;
        while idx < seg_end {
            let cur = &releases[idx];
            let resp = self.fetch_tilemap_entry(cur.release_num, tile).await?;
            let (found, next_idx) = eval_tilemap_step(index_by_num, idx, &resp);
            if let Some(d_idx) = found {
                discovered.push(d_idx);
            }
            idx = next_idx;
        }
        Ok(discovered)
    }

    async fn fetch_tilemap_entry(
        &self,
        release_num: u32,
        tile: WaybackTile,
    ) -> Result<TilemapResponse> {
        let cache_key = format!(
            "wayback:tilemap:{release_num}/{}/{}/{}",
            tile.z, tile.y, tile.x
        );
        let url = format!(
            "{}/{release_num}/{}/{}/{}",
            self.tilemap_base_url, tile.z, tile.y, tile.x
        );

        let egress = Arc::clone(&self.egress);
        let raw = self
            .cache
            .get_or_load_packet(&cache_key, 0, move || async move {
                match egress.fetch_bytes(&url, None, false).await? {
                    FetchOutcome::Bytes { data, .. } => Ok(data.to_vec()),
                    FetchOutcome::NotFound => Ok(br#"{"data":[0]}"#.to_vec()),
                    FetchOutcome::NotModified => Ok(br#"{"data":[0]}"#.to_vec()),
                }
            })
            .await?;

        serde_json::from_slice(&raw).map_err(|e| {
            GehiError::protocol(format!(
                "Failed to parse Esri tilemap JSON for release {release_num} tile ({}/{}/{}): {e}",
                tile.z, tile.x, tile.y
            ))
        })
    }

    /// Evaluates Wayback release availability across an AOI at zoom `z` using deduplicated
    /// `tilemap` change-detection probes over representative AOI tiles.
    pub async fn query_aoi_availability(
        &self,
        aoi: &Aoi,
        z: u8,
        date_from: Option<PackedDate>,
        date_to: Option<PackedDate>,
    ) -> Result<Vec<WaybackDateCoverage>> {
        if let (Some(from), Some(to)) = (date_from, date_to)
            && from > to
        {
            return Err(GehiError::invalid_input(format!(
                "date_from ({from}) cannot be after date_to ({to})"
            )));
        }

        let all_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if all_tiles.is_empty() {
            return Ok(Vec::new());
        }

        let sampled_tiles = select_representative_tiles(&all_tiles, MAX_AOI_SAMPLE_TILES);
        let sampled_count = sampled_tiles.len();
        let releases = Arc::new(self.fetch_releases(false).await?);

        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TILEMAP_PROBES));
        let mut tasks = Vec::with_capacity(sampled_count);

        for tile in sampled_tiles {
            let sem = Arc::clone(&sem);
            let releases = Arc::clone(&releases);
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let config_url = self.config_url.clone();
            let tilemap_base_url = self.tilemap_base_url.clone();

            tasks.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.map_err(|_| {
                    GehiError::cancelled("Wayback availability probe semaphore closed")
                })?;
                let client = WaybackClient {
                    egress,
                    cache,
                    config_url,
                    tilemap_base_url,
                };
                client.query_local_changes_for_tile(&releases, tile).await
            }));
        }

        // Aggregate: release_num -> (WaybackRelease, changed_tile_count)
        let mut counts: BTreeMap<u32, (WaybackRelease, usize)> = BTreeMap::new();
        for task in tasks {
            let changed_releases = task
                .await
                .map_err(|e| GehiError::io(format!("Wayback probe task panicked: {e}")))??;
            for rel in changed_releases {
                let entry = counts
                    .entry(rel.release_num)
                    .or_insert_with(|| (rel, 0usize));
                entry.1 += 1;
            }
        }

        let mut results: Vec<WaybackDateCoverage> = counts
            .into_values()
            .filter(|(rel, _)| {
                if let Some(from) = date_from
                    && rel.release_date < from
                {
                    return false;
                }
                if let Some(to) = date_to
                    && rel.release_date > to
                {
                    return false;
                }
                true
            })
            .map(|(rel, changed_tiles)| WaybackDateCoverage {
                release_num: rel.release_num,
                release_date: rel.release_date,
                item_title: rel.item_title,
                sampled_tiles: sampled_count,
                changed_tiles,
                coverage_ratio: (changed_tiles as f64) / (sampled_count as f64),
            })
            .collect();

        results.sort_by(|a, b| {
            b.release_date
                .cmp(&a.release_date)
                .then_with(|| b.release_num.cmp(&a.release_num))
        });

        Ok(results)
    }

    /// Fetches a Wayback JPEG tile through [`EgressPool`] with L1/L3 caching keyed by
    /// `wayback:{release_num}/{z}/{x}/{y}` and strict JPEG validation.
    pub async fn fetch_tile_jpeg(
        &self,
        release: &WaybackRelease,
        tile: WaybackTile,
    ) -> Result<Vec<u8>> {
        let url = release.tile_url(tile);
        if self.cache.is_missing(&url).await {
            return Err(GehiError::no_data(format!(
                "Wayback tile ({}/{}/{}) for release {} is cached as 404 Not Found",
                tile.z, tile.x, tile.y, release.release_num
            )));
        }

        let cache_key = format!(
            "wayback:{}/{}/{}/{}",
            release.release_num, tile.z, tile.x, tile.y
        );
        let egress = Arc::clone(&self.egress);
        let cache = Arc::clone(&self.cache);
        let url_for_fetch = url.clone();

        let bytes = self
            .cache
            .get_or_load_tile(
                &cache_key,
                release.release_num,
                release.release_date.0,
                false,
                move || async move {
                    match egress.fetch_bytes(&url_for_fetch, None, true).await? {
                        FetchOutcome::Bytes { data, .. } => {
                            let valid = validate_jpeg_bytes(&data)?;
                            Ok(valid.to_vec())
                        }
                        FetchOutcome::NotFound => {
                            cache.mark_missing(&url_for_fetch).await;
                            Err(GehiError::no_data(format!(
                                "Wayback tile not found (HTTP 404): {url_for_fetch}"
                            )))
                        }
                        FetchOutcome::NotModified => Err(GehiError::protocol(format!(
                            "Unexpected HTTP 304 Not Modified for uncached tile: {url_for_fetch}"
                        ))),
                    }
                },
            )
            .await?;

        Ok((*bytes).clone())
    }

    /// Convenience helper: fetches all AOI tiles for `release` at zoom `z`, decodes their JPEGs,
    /// and writes a native `EPSG:3857` tiled GeoTIFF via [`write_wayback_geotiff`].
    #[allow(clippy::too_many_arguments)]
    pub async fn download_geotiff(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_path: impl AsRef<Path>,
        compression: Compression,
        alpha: bool,
        clip_aoi: bool,
        overwrite: bool,
    ) -> Result<WaybackDownloadReport> {
        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if xyz_tiles.is_empty() {
            return Err(GehiError::no_data(format!(
                "AOI produced zero Wayback tiles at zoom {z}"
            )));
        }

        let mut decoded_tiles = Vec::with_capacity(xyz_tiles.len());
        for tile in xyz_tiles {
            let jpeg = self.fetch_tile_jpeg(release, tile).await?;
            let rgb = validate_and_decode_jpeg(&jpeg)?;
            decoded_tiles.push((tile, rgb));
        }

        write_wayback_geotiff(
            aoi,
            z,
            release,
            &decoded_tiles,
            out_path,
            compression,
            alpha,
            clip_aoi,
            overwrite,
        )
    }
}

fn select_representative_tiles(tiles: &[WaybackTile], max_samples: usize) -> Vec<WaybackTile> {
    if tiles.len() <= max_samples {
        return tiles.to_vec();
    }

    let mut picked = Vec::with_capacity(max_samples);
    let mut seen = HashSet::with_capacity(max_samples);

    let step = (tiles.len() - 1) as f64 / (max_samples - 1) as f64;
    for i in 0..max_samples {
        let idx = ((i as f64) * step).round() as usize;
        let tile = tiles[idx.min(tiles.len() - 1)];
        if seen.insert(tile) {
            picked.push(tile);
        }
    }
    picked
}

struct WebMercatorGridSpec {
    pixel_size_m: f64,
    raster_x0: i64,
    raster_x1: i64,
    raster_y0: i64,
    width: u32,
    height: u32,
    origin_x: f64,
    origin_y: f64,
    geotransform: [f64; 6],
}

impl WebMercatorGridSpec {
    fn from_bbox(bbox: &BBox, z: u8) -> Result<Self> {
        if z > WAYBACK_MAX_ZOOM {
            return Err(GehiError::invalid_input(format!(
                "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
            )));
        }
        if bbox.is_antimeridian_crossing() {
            return Err(GehiError::invalid_input(
                "EPSG:3857 GeoTIFF export does not support antimeridian-crossing bounding boxes directly; split the AOI across +/-180",
            ));
        }

        let global_px: u64 = (TILE_SIZE as u64) << z;
        let global_px_i64 = global_px as i64;
        let pixel_size_m = WEB_MERCATOR_WORLD_SPAN / (global_px as f64);

        let (min_mx, min_my) = lon_lat_to_epsg3857(bbox.west, bbox.south);
        let (max_mx, max_my) = lon_lat_to_epsg3857(bbox.east, bbox.north);

        let raster_x0 = (((min_mx + WEB_MERCATOR_HALF_WORLD) / pixel_size_m).floor() as i64)
            .clamp(0, global_px_i64 - 1);
        let raster_x1 = (((max_mx + WEB_MERCATOR_HALF_WORLD) / pixel_size_m).ceil() as i64)
            .clamp(raster_x0 + 1, global_px_i64);

        let raster_y0 = (((WEB_MERCATOR_HALF_WORLD - max_my) / pixel_size_m).floor() as i64)
            .clamp(0, global_px_i64 - 1);
        let raster_y1 = (((WEB_MERCATOR_HALF_WORLD - min_my) / pixel_size_m).ceil() as i64)
            .clamp(raster_y0 + 1, global_px_i64);

        let width = u32::try_from(raster_x1 - raster_x0).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Wayback raster width {} exceeds u32::MAX at zoom {z}",
                raster_x1 - raster_x0
            ))
        })?;
        let height = u32::try_from(raster_y1 - raster_y0).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Wayback raster height {} exceeds u32::MAX at zoom {z}",
                raster_y1 - raster_y0
            ))
        })?;

        let origin_x = -WEB_MERCATOR_HALF_WORLD + (raster_x0 as f64) * pixel_size_m;
        let origin_y = WEB_MERCATOR_HALF_WORLD - (raster_y0 as f64) * pixel_size_m;
        let geotransform = [origin_x, pixel_size_m, 0.0, origin_y, 0.0, -pixel_size_m];

        Ok(Self {
            pixel_size_m,
            raster_x0,
            raster_x1,
            raster_y0,
            width,
            height,
            origin_x,
            origin_y,
            geotransform,
        })
    }

    fn tiles_across(&self) -> usize {
        (self.width as usize).div_ceil(TILE_SIZE)
    }

    fn tiles_down(&self) -> usize {
        (self.height as usize).div_ceil(TILE_SIZE)
    }

    fn pixel_center_lon_lat(&self, px: u32, py: u32) -> (f64, f64) {
        let mx = self.origin_x + (f64::from(px) + 0.5) * self.pixel_size_m;
        let my = self.origin_y - (f64::from(py) + 0.5) * self.pixel_size_m;
        epsg3857_to_lon_lat(mx, my)
    }
}

/// Writes a pure-Rust **native `EPSG:3857` 256x256 tiled GeoTIFF** from decoded Wayback tiles.
///
/// - Emits exact Web Mercator GeoTIFF tags (`33550` ModelPixelScale in meters, `33922`
///   ModelTiepoint in EPSG:3857 meters, `34735` GeoKeyDirectoryTag for `EPSG:3857` /
///   `Linear_Meter`).
/// - Uses row-stripe streaming (`O(width)` RAM) and atomic persistence (`persist_noclobber` when
///   `!overwrite`, `persist` when `overwrite`).
#[allow(clippy::too_many_arguments)]
pub fn write_wayback_geotiff(
    aoi: &Aoi,
    z: u8,
    release: &WaybackRelease,
    tiles: &[(WaybackTile, RgbTile)],
    out_path: impl AsRef<Path>,
    compression: Compression,
    alpha: bool,
    clip_aoi: bool,
    overwrite: bool,
) -> Result<WaybackDownloadReport> {
    let out_path = out_path.as_ref().to_path_buf();

    if !overwrite && out_path.exists() {
        return Err(GehiError::invalid_input(format!(
            "Output file '{}' already exists (pass overwrite=true to replace)",
            out_path.display()
        )));
    }

    if alpha && matches!(compression, Compression::Jpeg { .. }) {
        return Err(GehiError::invalid_input(
            "JPEG-in-TIFF compression does not support 4-band RGBA alpha masks; use 3-band RGB or switch to Deflate/Zstd/Lzw",
        ));
    }

    if let Compression::Jpeg { quality } = compression
        && !(1..=100).contains(&quality)
    {
        return Err(GehiError::invalid_input(format!(
            "JPEG quality must be in 1..=100, got {quality}"
        )));
    }

    for (tile, _) in tiles {
        if tile.z != z {
            return Err(GehiError::invalid_input(format!(
                "Wayback tile ({}/{}/{}) zoom does not match requested zoom {z}",
                tile.z, tile.x, tile.y
            )));
        }
    }

    let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
    let bands: usize = if alpha { 4 } else { 3 };

    let parent_dir = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p).map_err(|e| {
                GehiError::io(format!(
                    "Failed to create parent directory '{}': {e}",
                    p.display()
                ))
            })?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };

    let temp_file = NamedTempFile::new_in(&parent_dir).map_err(|e| {
        GehiError::io(format!(
            "Failed to create temporary GeoTIFF file in '{}': {e}",
            parent_dir.display()
        ))
    })?;

    let write_opts = WriteOptions {
        byte_order: ByteOrder::LittleEndian,
        variant: TiffVariant::Auto,
    };
    let buf_writer = BufWriter::with_capacity(1024 * 1024, temp_file);
    let mut writer = TiffWriter::new(buf_writer, write_opts)
        .map_err(|e| GehiError::io(format!("Failed to initialize TIFF writer: {e}")))?;

    let mut builder = ImageBuilder::new(grid.width, grid.height)
        .sample_type::<u8>()
        .samples_per_pixel(bands as u16)
        .planar_configuration(PlanarConfiguration::Chunky)
        .tiles(TILE_SIZE as u32, TILE_SIZE as u32);

    match compression {
        Compression::Jpeg { quality } => {
            builder = builder
                .photometric(PhotometricInterpretation::YCbCr)
                .jpeg_options(JpegOptions { quality });
        }
        Compression::Deflate => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::Deflate)
                .deflate_level(DEFAULT_DEFLATE_LEVEL)
                .predictor(Predictor::Horizontal);
        }
        Compression::Zstd => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::Zstd)
                .predictor(Predictor::Horizontal);
        }
        Compression::Lzw => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::Lzw)
                .predictor(Predictor::Horizontal);
        }
        Compression::None => {
            builder = builder
                .photometric(PhotometricInterpretation::Rgb)
                .compression(tiff_core::Compression::None)
                .predictor(Predictor::None);
        }
    }

    if alpha {
        builder = builder.extra_samples(vec![ExtraSample::UnassociatedAlpha]);
    }

    builder = builder
        .tag(Tag::new(
            TAG_MODEL_PIXEL_SCALE,
            TagValue::Double(vec![grid.pixel_size_m, grid.pixel_size_m, 0.0]),
        ))
        .tag(Tag::new(
            TAG_MODEL_TIEPOINT,
            TagValue::Double(vec![0.0, 0.0, 0.0, grid.origin_x, grid.origin_y, 0.0]),
        ))
        .tag(Tag::new(
            TAG_GEO_KEY_DIRECTORY,
            TagValue::Short(GeoCrs::Epsg3857.geo_key_directory().to_vec()),
        ));

    let handle = writer
        .add_image(builder)
        .map_err(|e| GehiError::io(format!("Failed to add EPSG:3857 GeoTIFF IFD: {e}")))?;

    let width = grid.width as usize;
    let tiles_across = grid.tiles_across();
    let tiles_down = grid.tiles_down();
    let mut stripe_buf = Vec::new();
    let mut block_buf = vec![0u8; TILE_SIZE * TILE_SIZE * bands];

    for stripe_row in 0..tiles_down {
        let stripe_h =
            ((grid.height as usize).saturating_sub(stripe_row * TILE_SIZE)).min(TILE_SIZE);
        let stripe_y0 = grid.raster_y0 + (stripe_row as i64) * (TILE_SIZE as i64);
        let stripe_y1 = stripe_y0 + (stripe_h as i64);

        let stripe_len = width * stripe_h * bands;
        if stripe_buf.len() != stripe_len {
            stripe_buf.resize(stripe_len, 0);
        }
        stripe_buf.fill(0);

        for (tile, rgb) in tiles {
            let tile_x = i64::from(tile.x) * (TILE_SIZE as i64);
            let tile_y = i64::from(tile.y) * (TILE_SIZE as i64);

            let ox0 = tile_x.max(grid.raster_x0);
            let ox1 = (tile_x + TILE_SIZE as i64).min(grid.raster_x1);
            let oy0 = tile_y.max(stripe_y0);
            let oy1 = (tile_y + TILE_SIZE as i64).min(stripe_y1);

            if ox0 >= ox1 || oy0 >= oy1 {
                continue;
            }

            let src_x0 = (ox0 - tile_x) as usize;
            let dst_x0 = (ox0 - grid.raster_x0) as usize;
            let copy_w = (ox1 - ox0) as usize;

            for gy in oy0..oy1 {
                let src_y = (gy - tile_y) as usize;
                let dst_y = (gy - stripe_y0) as usize;
                let src_row_base = (src_y * TILE_SIZE + src_x0) * 3;
                let dst_row_base = (dst_y * width + dst_x0) * bands;

                if bands == 3 {
                    let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                    stripe_buf[dst_row_base..dst_row_base + copy_w * 3].copy_from_slice(src_slice);
                } else {
                    let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                    let dst_slice = &mut stripe_buf[dst_row_base..dst_row_base + copy_w * 4];
                    for (s_px, d_px) in src_slice
                        .as_chunks::<3>()
                        .0
                        .iter()
                        .zip(dst_slice.as_chunks_mut::<4>().0.iter_mut())
                    {
                        d_px[0] = s_px[0];
                        d_px[1] = s_px[1];
                        d_px[2] = s_px[2];
                        d_px[3] = 255;
                    }
                }
            }
        }

        if clip_aoi {
            let py_base = (stripe_row * TILE_SIZE) as u32;
            for local_y in 0..stripe_h {
                let py = py_base + (local_y as u32);
                let row_off = local_y * width * bands;
                for px in 0..width {
                    let idx = row_off + px * bands;
                    if bands == 4 && stripe_buf[idx + 3] == 0 {
                        continue;
                    }
                    let (lon, lat) = grid.pixel_center_lon_lat(px as u32, py);
                    if !aoi.contains_point(lon, lat) {
                        stripe_buf[idx] = 0;
                        stripe_buf[idx + 1] = 0;
                        stripe_buf[idx + 2] = 0;
                        if bands == 4 {
                            stripe_buf[idx + 3] = 0;
                        }
                    }
                }
            }
        }

        for tx in 0..tiles_across {
            let x_off = tx * TILE_SIZE;
            let block_w = (width - x_off).min(TILE_SIZE);
            let row_bytes = block_w * bands;
            if block_w < TILE_SIZE || stripe_h < TILE_SIZE {
                block_buf.fill(0);
            }
            for local_y in 0..stripe_h {
                let src_off = (local_y * width + x_off) * bands;
                let dst_off = local_y * TILE_SIZE * bands;
                block_buf[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&stripe_buf[src_off..src_off + row_bytes]);
            }

            let block_index = stripe_row * tiles_across + tx;
            writer
                .write_block(&handle, block_index, &block_buf)
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to write EPSG:3857 GeoTIFF block {block_index} ({tx},{stripe_row}): {e}"
                    ))
                })?;
        }
    }

    let buf_writer = writer
        .finish()
        .map_err(|e| GehiError::io(format!("Failed to finalize EPSG:3857 GeoTIFF: {e}")))?;

    let temp_file = buf_writer.into_inner().map_err(|e| {
        GehiError::io(format!(
            "Failed to flush EPSG:3857 GeoTIFF buffer: {}",
            e.error()
        ))
    })?;

    temp_file
        .as_file()
        .sync_all()
        .map_err(|e| GehiError::io(format!("Failed to sync EPSG:3857 GeoTIFF temp file: {e}")))?;

    let bytes_written = temp_file.as_file().metadata().map(|m| m.len()).unwrap_or(0);

    if overwrite {
        temp_file.persist(&out_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to atomically persist EPSG:3857 GeoTIFF to '{}': {}",
                out_path.display(),
                e.error
            ))
        })?;
    } else {
        temp_file.persist_noclobber(&out_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist EPSG:3857 GeoTIFF without overwrite to '{}': {}",
                out_path.display(),
                e.error
            ))
        })?;
    }

    Ok(WaybackDownloadReport {
        path: out_path,
        release_num: release.release_num,
        release_date: release.release_date,
        item_title: release.item_title.clone(),
        zoom: z,
        width: grid.width,
        height: grid.height,
        bands,
        tiles_written: tiles.len(),
        bytes_written,
        geotransform: grid.geotransform,
        crs: GeoCrs::Epsg3857.as_str().to_string(),
    })
}
