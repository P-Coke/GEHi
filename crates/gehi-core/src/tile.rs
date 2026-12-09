use crate::error::{GehiError, Result};
use chrono::NaiveDate;
use geo::{BoundingRect, Contains, Intersects};
use geo_types::{Coord, Geometry, GeometryCollection, Point, Rect};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use wkt::TryFromWkt;

/// Maximum supported Keyhole zoom level (matches LibGoogleEarth `KeyholeTile.MaxLevel = 30`).
pub const MAX_LEVEL: u8 = 30;

/// Minimum valid Keyhole packed JPEG date (`0001-01-01` = `(1 << 9) | (1 << 5) | 1 = 545`).
/// Sentinel dates `<= MIN_JPEG_DATE` must be ignored.
pub const MIN_JPEG_DATE: u32 = 545;

const SUBINDEX_MAX_SZ: usize = 4;
const EARTH_RADIUS_KM: f64 = 6371.0088;
const MAX_ENUMERATED_TILES: u64 = 5_000_000;

/// Geographic bounding box in EPSG:4326 degrees `(west, south, east, north)`.
///
/// Antimeridian-crossing boxes are represented with `west > east` (e.g. `west = 170, east = -170`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BBox {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

impl BBox {
    /// Constructs and validates a geographic EPSG:4326 bounding box.
    pub fn new(west: f64, south: f64, east: f64, north: f64) -> Result<Self> {
        if !west.is_finite() || !south.is_finite() || !east.is_finite() || !north.is_finite() {
            return Err(GehiError::invalid_input(
                "BBox coordinates must be finite numbers",
            ));
        }
        if south.abs() > 90.0 || north.abs() > 90.0 {
            return Err(GehiError::invalid_input(format!(
                "Latitude out of range [-90, 90]: south={south}, north={north}"
            ))
            .with_hint(
                "Expected (west, south, east, north) in EPSG:4326 degrees (lon in [-180,180], lat in [-90,90]). Did you swap latitude and longitude?",
            ));
        }
        if west.abs() > 180.0 || east.abs() > 180.0 {
            return Err(GehiError::invalid_input(format!(
                "Longitude out of range [-180, 180]: west={west}, east={east}"
            )));
        }
        if south > north {
            return Err(GehiError::invalid_input(format!(
                "BBox south ({south}) cannot be greater than north ({north})"
            )));
        }
        Ok(Self {
            west,
            south,
            east,
            north,
        })
    }

    /// Parses `"west,south,east,north"` string into a validated `BBox`.
    pub fn parse_str(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(GehiError::invalid_input(format!(
                "Expected 4 comma-separated coordinates 'west,south,east,north', got: '{s}'"
            )));
        }
        let parse_coord = |raw: &str, name: &str| -> Result<f64> {
            raw.parse::<f64>().map_err(|_| {
                GehiError::invalid_input(format!("Invalid float for bbox {name}: '{raw}'"))
            })
        };
        let west = parse_coord(parts[0], "west")?;
        let south = parse_coord(parts[1], "south")?;
        let east = parse_coord(parts[2], "east")?;
        let north = parse_coord(parts[3], "north")?;
        Self::new(west, south, east, north)
    }

    /// Returns true if the bounding box crosses the 180/-180 antimeridian (`west > east`).
    pub fn is_antimeridian_crossing(&self) -> bool {
        self.west > self.east
    }

    /// Approximate spherical surface area in square kilometers (WGS84 mean radius).
    pub fn area_km2(&self) -> f64 {
        let south_clamped = self.south.clamp(-90.0, 90.0).to_radians();
        let north_clamped = self.north.clamp(-90.0, 90.0).to_radians();
        if north_clamped <= south_clamped {
            return 0.0;
        }
        let delta_lon_deg = if self.is_antimeridian_crossing() {
            (180.0 - self.west) + (self.east + 180.0)
        } else {
            (self.east - self.west).max(0.0)
        };
        let delta_lon_rad = delta_lon_deg.to_radians();
        EARTH_RADIUS_KM
            * EARTH_RADIUS_KM
            * delta_lon_rad
            * (north_clamped.sin() - south_clamped.sin())
    }

    /// Splits an antimeridian-crossing bbox into two non-crossing segments `[west, 180]` and `[-180, east]`.
    pub fn split_antimeridian(&self) -> Vec<BBox> {
        if self.is_antimeridian_crossing() {
            vec![
                BBox {
                    west: self.west,
                    south: self.south,
                    east: 180.0,
                    north: self.north,
                },
                BBox {
                    west: -180.0,
                    south: self.south,
                    east: self.east,
                    north: self.north,
                },
            ]
        } else {
            vec![*self]
        }
    }

    /// Returns true if `self` intersects `other` (supports antimeridian crossing).
    pub fn intersects(&self, other: &BBox) -> bool {
        if self.north < other.south || self.south > other.north {
            return false;
        }
        for a in self.split_antimeridian() {
            for b in other.split_antimeridian() {
                if a.east >= b.west && a.west <= b.east {
                    return true;
                }
            }
        }
        false
    }

    /// Returns true if `(lon, lat)` falls inside `self` (inclusive of edges).
    pub fn contains_point(&self, lon: f64, lat: f64) -> bool {
        if lat < self.south || lat > self.north {
            return false;
        }
        if self.is_antimeridian_crossing() {
            lon >= self.west || lon <= self.east
        } else {
            lon >= self.west && lon <= self.east
        }
    }
}

/// Packed Keyhole imagery date: `(year << 9) | (month << 5) | day`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PackedDate(pub u32);

impl PackedDate {
    pub const MIN_JPEG_DATE: u32 = MIN_JPEG_DATE;

    /// Constructs a `PackedDate` from calendar `(year, month, day)`.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Result<Self> {
        if !(2..=9999).contains(&year) {
            return Err(GehiError::invalid_input(format!(
                "Year out of valid Keyhole range [2, 9999]: {year}"
            )));
        }
        if NaiveDate::from_ymd_opt(year, month, day).is_none() {
            return Err(GehiError::invalid_input(format!(
                "Invalid calendar date: {year:04}-{month:02}-{day:02}"
            )));
        }
        let packed = ((year as u32) << 9) | (month << 5) | day;
        if packed <= Self::MIN_JPEG_DATE {
            return Err(GehiError::invalid_input(format!(
                "Packed date {packed} is <= MIN_JPEG_DATE ({})",
                Self::MIN_JPEG_DATE
            )));
        }
        Ok(Self(packed))
    }

    /// Validates and wraps a raw Keyhole packed date integer.
    pub fn from_packed(raw: u32) -> Result<Self> {
        if raw <= Self::MIN_JPEG_DATE {
            return Err(GehiError::invalid_input(format!(
                "Packed date {raw} is <= MIN_JPEG_DATE ({})",
                Self::MIN_JPEG_DATE
            )));
        }
        let year = (raw >> 9) as i32;
        let month = (raw >> 5) & 0x0f;
        let day = raw & 0x1f;
        if year <= 1 || NaiveDate::from_ymd_opt(year, month, day).is_none() {
            return Err(GehiError::invalid_input(format!(
                "Invalid Keyhole packed date {raw} ({year:04}-{month:02}-{day:02})"
            )));
        }
        Ok(Self(raw))
    }

    /// Parses an ISO-8601 date string (`YYYY-MM-DD`).
    pub fn parse_iso(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let d = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|_| {
            GehiError::invalid_input(format!(
                "Invalid ISO date '{s}'; expected format YYYY-MM-DD"
            ))
        })?;
        use chrono::Datelike;
        Self::from_ymd(d.year(), d.month(), d.day())
    }

    pub const fn year(self) -> i32 {
        (self.0 >> 9) as i32
    }

    pub const fn month(self) -> u32 {
        (self.0 >> 5) & 0x0f
    }

    pub const fn day(self) -> u32 {
        self.0 & 0x1f
    }

    pub fn to_naive_date(self) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(self.year(), self.month(), self.day())
    }

    pub fn to_iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year(), self.month(), self.day())
    }

    pub fn to_hex(self) -> String {
        format!("{:x}", self.0)
    }
}

impl fmt::Display for PackedDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}",
            self.year(),
            self.month(),
            self.day()
        )
    }
}

/// A square Keyhole Plate Carrée tile in EPSG:4326 (`[-180, 180]^2`, rows increase northward).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyholeTile {
    pub row: u32,
    pub col: u32,
    pub level: u8,
    pub path: String,
    pub subindex: u32,
}

impl KeyholeTile {
    /// Returns the root Keyhole tile (`"0"`, level 0, row 0, col 0, subindex 0).
    pub fn root() -> Self {
        Self {
            row: 0,
            col: 0,
            level: 0,
            path: "0".to_string(),
            subindex: 0,
        }
    }

    pub fn is_root(&self) -> bool {
        self.path == "0"
    }

    /// Validates a rooted Keyhole quadtree path string (`"0"` followed by `'0'..='3'`, max length `MAX_LEVEL + 1`).
    pub fn validate_path(path: &str) -> Result<()> {
        let bytes = path.as_bytes();
        if bytes.is_empty() {
            return Err(GehiError::invalid_input("Quadtree path cannot be empty"));
        }
        if bytes.len() > (MAX_LEVEL as usize + 1) {
            return Err(GehiError::invalid_input(format!(
                "Quadtree path length {} exceeds max {}",
                bytes.len(),
                MAX_LEVEL as usize + 1
            )));
        }
        if bytes[0] != b'0' {
            return Err(GehiError::invalid_input(format!(
                "Quadtree path must begin with '0', got '{path}'"
            )));
        }
        if !bytes.iter().all(|b| matches!(b, b'0'..=b'3')) {
            return Err(GehiError::invalid_input(format!(
                "Quadtree path may only contain characters '0'..'3', got '{path}'"
            )));
        }
        Ok(())
    }

    /// Computes the Keyhole packet subindex (`0..=84` for root packet, `1..=340` for sub-packets).
    pub fn subindex(path: &str) -> Result<u32> {
        Self::validate_path(path)?;
        if path.len() <= SUBINDEX_MAX_SZ {
            Ok(root_subindex_unchecked(path))
        } else {
            let start = ((path.len() - 1) / SUBINDEX_MAX_SZ) * SUBINDEX_MAX_SZ;
            let suffix = &path[start..];
            let first = (suffix.as_bytes()[0] - b'0') as u32;
            Ok(root_subindex_unchecked(suffix) + first * 85 + 1)
        }
    }

    /// Converts geographic `(lon, lat)` in EPSG:4326 degrees to Keyhole `(row, col)` at `level`.
    ///
    /// Rows increase **northward**; columns increase **eastward**.
    pub fn lon_lat_to_row_col(lon: f64, lat: f64, level: u8) -> Result<(u32, u32)> {
        if level > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {level} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }
        if !lon.is_finite() || !lat.is_finite() {
            return Err(GehiError::invalid_input(
                "Longitude and latitude must be finite numbers",
            ));
        }
        if lat.abs() > 90.0 {
            return Err(GehiError::invalid_input(format!(
                "Latitude {lat} is out of valid range [-90, 90]"
            ))
            .with_hint(
                "Coordinates are ordered (lon, lat). Did you swap latitude and longitude?",
            ));
        }
        if lon.abs() > 180.0 {
            return Err(GehiError::invalid_input(format!(
                "Longitude {lon} is out of valid range [-180, 180]"
            )));
        }
        let num_tiles = 1u64 << level;
        let max_idx = (num_tiles - 1) as f64;
        let row = (((lat + 180.0) / 360.0) * (num_tiles as f64))
            .floor()
            .clamp(0.0, max_idx) as u32;
        let col = (((lon + 180.0) / 360.0) * (num_tiles as f64))
            .floor()
            .clamp(0.0, max_idx) as u32;
        Ok((row, col))
    }

    /// Constructs a `KeyholeTile` from `(row, col, level)`.
    pub fn from_row_col(row: u32, col: u32, level: u8) -> Result<Self> {
        if level > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {level} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }
        let num_tiles = 1u64 << level;
        if (row as u64) >= num_tiles || (col as u64) >= num_tiles {
            return Err(GehiError::invalid_input(format!(
                "Tile (row={row}, col={col}) out of range for level {level} (0..{})",
                num_tiles - 1
            )));
        }

        let mut chars = vec![b'0'; level as usize + 1];
        let mut r = row;
        let mut c = col;
        for i in (0..=level as usize).rev() {
            let rb = r & 1;
            let cb = c & 1;
            r >>= 1;
            c >>= 1;
            chars[i] = ((rb << 1) | (rb ^ cb)) as u8 + b'0';
        }
        // SAFETY: chars only contains ASCII digits '0'..='3'.
        let path = String::from_utf8(chars).expect("valid ascii digits");
        let subindex = Self::subindex(&path)?;
        Ok(Self {
            row,
            col,
            level,
            path,
            subindex,
        })
    }

    /// Constructs a `KeyholeTile` from a rooted quadtree path string (e.g. `"0301320302212323"`).
    pub fn from_path(path: &str) -> Result<Self> {
        Self::validate_path(path)?;
        let mut row: u32 = 0;
        let mut col: u32 = 0;
        for &b in path.as_bytes() {
            let cell = (b & 3) as u32;
            let rb = cell >> 1;
            let cb = rb ^ (cell & 1);
            row = (row << 1) | rb;
            col = (col << 1) | cb;
        }
        let level = (path.len() - 1) as u8;
        let subindex = Self::subindex(path)?;
        Ok(Self {
            row,
            col,
            level,
            path: path.to_string(),
            subindex,
        })
    }

    /// Constructs a `KeyholeTile` covering `(lon, lat)` at `level`.
    pub fn from_lon_lat(lon: f64, lat: f64, level: u8) -> Result<Self> {
        let (row, col) = Self::lon_lat_to_row_col(lon, lat, level)?;
        Self::from_row_col(row, col, level)
    }

    /// Returns the intermediate sub-packet prefix tiles (`path[..4]`, `path[..8]`, ... strictly shorter than `path.len()`),
    /// matching `LibGoogleEarth`'s `KeyholeTile.Indices` / `EnumerateIndices`.
    ///
    /// Note: The root packet `"0"` is always fetched first before traversing `packet_prefixes()`.
    pub fn packet_prefixes(&self) -> Vec<KeyholeTile> {
        let mut prefixes = Vec::new();
        let mut end = SUBINDEX_MAX_SZ;
        while end < self.path.len() {
            prefixes.push(
                Self::from_path(&self.path[..end])
                    .expect("prefix of validated path is always valid"),
            );
            end += SUBINDEX_MAX_SZ;
        }
        prefixes
    }

    /// Returns the immediate parent tile `(row / 2, col / 2, level - 1)`, or `None` for the root tile.
    pub fn parent(&self) -> Option<KeyholeTile> {
        if self.level == 0 {
            return None;
        }
        let parent_path = &self.path[..self.path.len() - 1];
        let subindex = Self::subindex(parent_path).expect("parent of validated path is valid");
        Some(KeyholeTile {
            row: self.row >> 1,
            col: self.col >> 1,
            level: self.level - 1,
            path: parent_path.to_string(),
            subindex,
        })
    }

    /// Returns the Plate Carrée bounds of this tile in degrees.
    ///
    /// Note: For low zoom levels (`level <= 1`), Keyhole's `[-180, 180]^2` grid spans `[-180, 180]` in latitude.
    pub fn bounds(&self) -> BBox {
        let num_tiles = (1u64 << self.level) as f64;
        let step = 360.0 / num_tiles;
        let west = self.col as f64 * step - 180.0;
        let east = (self.col as f64 + 1.0) * step - 180.0;
        let south = self.row as f64 * step - 180.0;
        let north = (self.row as f64 + 1.0) * step - 180.0;
        BBox {
            west,
            south,
            east,
            north,
        }
    }

    /// Returns the tile center `(lon, lat)` in degrees.
    pub fn center(&self) -> (f64, f64) {
        let num_tiles = (1u64 << self.level) as f64;
        let step = 360.0 / num_tiles;
        let lon = (self.col as f64 + 0.5) * step - 180.0;
        let lat = (self.row as f64 + 0.5) * step - 180.0;
        (lon, lat)
    }
}

impl fmt::Display for KeyholeTile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

fn root_subindex_unchecked(s: &str) -> u32 {
    let mut sub: u32 = 0;
    for &b in &s.as_bytes()[1..] {
        sub = sub * (SUBINDEX_MAX_SZ as u32) + ((b - b'0') as u32) + 1;
    }
    sub
}

/// Area of Interest (AOI) represented either as an axis-aligned `BBox` or an arbitrary `geo::Geometry`.
#[derive(Debug, Clone)]
pub enum Aoi {
    BBox(BBox),
    Geometry { geom: Geometry<f64>, bbox: BBox },
}

impl Aoi {
    pub fn from_bbox(bbox: BBox) -> Self {
        Self::BBox(bbox)
    }

    /// Parses GeoJSON (`Geometry`, `Feature`, or `FeatureCollection`) into an `Aoi::Geometry`.
    pub fn from_geojson_str(s: &str) -> Result<Self> {
        let gj: geojson::GeoJson = s
            .parse()
            .map_err(|e| GehiError::invalid_input(format!("Failed to parse GeoJSON: {e}")))?;
        let geom = geojson_to_geometry(gj)?;
        Self::from_geometry(geom)
    }

    /// Parses a WKT geometry string (e.g., `POLYGON((...))`) into an `Aoi::Geometry`.
    pub fn from_wkt_str(s: &str) -> Result<Self> {
        let geom = Geometry::<f64>::try_from_wkt_str(s.trim())
            .map_err(|e| GehiError::invalid_input(format!("Failed to parse WKT geometry: {e}")))?;
        Self::from_geometry(geom)
    }

    /// Loads an AOI from a GeoJSON or WKT file on disk.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path_ref = path.as_ref();
        let contents = std::fs::read_to_string(path_ref).map_err(|e| {
            GehiError::io(format!(
                "Failed to read AOI file '{}': {e}",
                path_ref.display()
            ))
        })?;
        let trimmed = contents.trim();
        if trimmed.is_empty() {
            return Err(GehiError::invalid_input(format!(
                "AOI file '{}' is empty",
                path_ref.display()
            )));
        }
        let ext = path_ref
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("wkt") => Self::from_wkt_str(trimmed),
            Some("geojson" | "json") => Self::from_geojson_str(trimmed),
            _ => {
                if trimmed.starts_with('{') {
                    Self::from_geojson_str(trimmed)
                } else {
                    Self::from_wkt_str(trimmed).or_else(|_| Self::from_geojson_str(trimmed))
                }
            }
        }
    }

    /// Wraps a `geo::Geometry<f64>` and computes its validated geographic bounding box.
    pub fn from_geometry(geom: Geometry<f64>) -> Result<Self> {
        let rect = geom.bounding_rect().ok_or_else(|| {
            GehiError::invalid_input("AOI geometry is empty or has no bounding box")
        })?;
        let min = rect.min();
        let max = rect.max();
        let bbox = BBox::new(min.x, min.y, max.x, max.y)?;
        Ok(Self::Geometry { geom, bbox })
    }

    /// Returns the outer bounding box of this AOI.
    pub fn bounds(&self) -> BBox {
        match self {
            Self::BBox(b) => *b,
            Self::Geometry { bbox, .. } => *bbox,
        }
    }

    /// Returns true if this AOI intersects the given `KeyholeTile`.
    pub fn intersects_tile(&self, tile: &KeyholeTile) -> bool {
        let tb = tile.bounds();
        match self {
            Self::BBox(b) => b.intersects(&tb),
            Self::Geometry { geom, bbox } => {
                if !bbox.intersects(&tb) {
                    return false;
                }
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
                geom.intersects(&rect)
            }
        }
    }

    /// Returns true if the geographic point `(lon, lat)` lies inside or on the boundary of this AOI.
    pub fn contains_point(&self, lon: f64, lat: f64) -> bool {
        match self {
            Self::BBox(b) => b.contains_point(lon, lat),
            Self::Geometry { geom, bbox } => {
                if !bbox.contains_point(lon, lat) {
                    return false;
                }
                let pt = Point::new(lon, lat);
                geom.contains(&pt) || geom.intersects(&pt)
            }
        }
    }

    /// Estimates the bounding-box tile count at `zoom` without allocating tile vectors.
    pub fn bbox_tile_count(&self, zoom: u8) -> Result<u64> {
        if zoom > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {zoom} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }
        let mut total: u64 = 0;
        for seg in self.bounds().split_antimeridian() {
            let (r0, r1, c0, c1) = bbox_tile_ranges(&seg, zoom);
            let rows = (r1 as u64).saturating_sub(r0 as u64) + 1;
            let cols = (c1 as u64).saturating_sub(c0 as u64) + 1;
            total = total.saturating_add(rows.saturating_mul(cols));
        }
        Ok(total)
    }

    /// Enumerates all `KeyholeTile`s at `zoom` intersecting this AOI (ordered south-to-north by row, west-to-east by col).
    pub fn tiles_for_zoom(&self, zoom: u8) -> Result<Vec<KeyholeTile>> {
        let est = self.bbox_tile_count(zoom)?;
        if est > MAX_ENUMERATED_TILES {
            return Err(GehiError::budget_exceeded(format!(
                "AOI bounding box covers {est} tiles at zoom {zoom}, exceeding hard safety limit {MAX_ENUMERATED_TILES}"
            )));
        }

        let mut tiles = Vec::with_capacity((est as usize).min(65_536));
        for seg in self.bounds().split_antimeridian() {
            let (r0, r1, c0, c1) = bbox_tile_ranges(&seg, zoom);
            for row in r0..=r1 {
                for col in c0..=c1 {
                    let tile = KeyholeTile::from_row_col(row, col, zoom)?;
                    match self {
                        Self::BBox(_) => tiles.push(tile),
                        Self::Geometry { .. } => {
                            if self.intersects_tile(&tile) {
                                tiles.push(tile);
                            }
                        }
                    }
                }
            }
        }
        Ok(tiles)
    }
}

fn bbox_tile_ranges(bbox: &BBox, zoom: u8) -> (u32, u32, u32, u32) {
    let num_tiles = (1u64 << zoom) as f64;
    let max_idx = (1u64 << zoom) as i64 - 1;

    let col_min = (((bbox.west + 180.0) / 360.0) * num_tiles)
        .floor()
        .clamp(0.0, max_idx as f64) as i64;
    let col_max = if bbox.east > bbox.west {
        ((((bbox.east + 180.0) / 360.0) * num_tiles).ceil() as i64 - 1).clamp(col_min, max_idx)
    } else {
        col_min
    };

    let row_min = (((bbox.south + 180.0) / 360.0) * num_tiles)
        .floor()
        .clamp(0.0, max_idx as f64) as i64;
    let row_max = if bbox.north > bbox.south {
        ((((bbox.north + 180.0) / 360.0) * num_tiles).ceil() as i64 - 1).clamp(row_min, max_idx)
    } else {
        row_min
    };

    (
        row_min as u32,
        row_max as u32,
        col_min as u32,
        col_max as u32,
    )
}

fn geojson_to_geometry(gj: geojson::GeoJson) -> Result<Geometry<f64>> {
    match gj {
        geojson::GeoJson::Geometry(g) => Geometry::<f64>::try_from(g)
            .map_err(|e| GehiError::invalid_input(format!("Invalid GeoJSON geometry: {e}"))),
        geojson::GeoJson::Feature(f) => {
            let g = f
                .geometry
                .ok_or_else(|| GehiError::invalid_input("GeoJSON Feature has null geometry"))?;
            Geometry::<f64>::try_from(g).map_err(|e| {
                GehiError::invalid_input(format!("Invalid GeoJSON Feature geometry: {e}"))
            })
        }
        geojson::GeoJson::FeatureCollection(fc) => {
            let mut geoms = Vec::new();
            for feature in fc.features {
                if let Some(g) = feature.geometry {
                    let converted = Geometry::<f64>::try_from(g).map_err(|e| {
                        GehiError::invalid_input(format!(
                            "Invalid geometry inside GeoJSON FeatureCollection: {e}"
                        ))
                    })?;
                    geoms.push(converted);
                }
            }
            if geoms.is_empty() {
                return Err(GehiError::invalid_input(
                    "GeoJSON FeatureCollection contains no geometries",
                ));
            }
            if geoms.len() == 1 {
                Ok(geoms.pop().unwrap())
            } else {
                Ok(Geometry::GeometryCollection(GeometryCollection(geoms)))
            }
        }
    }
}
