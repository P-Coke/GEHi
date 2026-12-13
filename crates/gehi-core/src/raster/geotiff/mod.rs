mod gdal;
mod sidecar;
mod writer;

pub use gdal::{
    GeoTiffMetadata, bounds_from_geotransform, discover_gdalwarp, inspect_geotiff_metadata,
    reproject_with_gdalwarp,
};
pub use sidecar::{
    write_preview_png, write_preview_png_with_overwrite, write_world_file,
    write_world_file_from_geotransform, write_world_file_with_overwrite,
};
pub use writer::StreamingGeoTiffWriter;

use crate::error::{GehiError, Result};
use crate::raster::decode::TILE_SIZE;
use crate::tile::{BBox, KeyholeTile, MAX_LEVEL};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Fast Deflate compression level for GeoTIFF tiles (~4-5x faster than default level 6
/// on photographic RGB satellite imagery with virtually identical output size).
const DEFAULT_DEFLATE_LEVEL: u32 = 2;

/// Default safety cap (512 MiB) for in-memory raster / stripe / preview allocations.
pub const DEFAULT_MAX_RASTER_BYTES: u64 = 512 * 1024 * 1024;

/// GeoTIFF tag code for `ModelPixelScaleTag`.
pub const TAG_MODEL_PIXEL_SCALE: u16 = 33550;
/// GeoTIFF tag code for `ModelTiepointTag`.
pub const TAG_MODEL_TIEPOINT: u16 = 33922;
/// GeoTIFF tag code for `GeoKeyDirectoryTag`.
pub const TAG_GEO_KEY_DIRECTORY: u16 = 34735;

/// Exact GeoKeyDirectoryTag values for EPSG:4326 Geographic WGS84 (PixelIsArea, Angular_Degree):
/// - Header: `[1, 1, 0, 4]` (version 1.1.0, 4 keys)
/// - `GTModelTypeGeoKey (1024) = 2` (`ModelTypeGeographic`)
/// - `GTRasterTypeGeoKey (1025) = 1` (`RasterPixelIsArea`)
/// - `GeographicTypeGeoKey (2048) = 4326` (`GCS_WGS_84`)
/// - `GeogAngularUnitsGeoKey (2054) = 9102` (`Angular_Degree`)
pub const EPSG_4326_GEO_KEY_DIRECTORY: [u16; 20] = [
    1, 1, 0, 4, // header
    1024, 0, 1, 2, // GTModelTypeGeoKey = ModelTypeGeographic
    1025, 0, 1, 1, // GTRasterTypeGeoKey = RasterPixelIsArea
    2048, 0, 1, 4326, // GeographicTypeGeoKey = EPSG:4326
    2054, 0, 1, 9102, // GeogAngularUnitsGeoKey = Angular_Degree
];

/// GeoTIFF block compression method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Compression {
    #[default]
    Deflate,
    Zstd,
    Lzw,
    Jpeg {
        quality: u8,
    },
    None,
}

impl Compression {
    /// Canonical lowercase label matching CLI/Python compression names.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deflate => "deflate",
            Self::Zstd => "zstd",
            Self::Lzw => "lzw",
            Self::Jpeg { .. } => "jpeg",
            Self::None => "none",
        }
    }

    /// Parses canonical GeoTIFF compression names (`jpeg-passthrough`, `deflate`, `zstd`, `lzw`,
    /// `jpeg`/`jpg`, `none`/`uncompressed`), returning `(Compression, jpeg_passthrough)`.
    pub fn parse_with_passthrough(raw: &str, jpeg_quality: u8) -> Result<(Self, bool)> {
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "jpeg-passthrough" => Ok((Self::Deflate, true)),
            "deflate" => Ok((Self::Deflate, false)),
            "zstd" => Ok((Self::Zstd, false)),
            "lzw" => Ok((Self::Lzw, false)),
            "jpeg" | "jpg" => {
                if !(1..=100).contains(&jpeg_quality) {
                    return Err(GehiError::invalid_input(format!(
                        "jpeg_quality must be in 1..=100, got {jpeg_quality}"
                    )));
                }
                Ok((
                    Self::Jpeg {
                        quality: jpeg_quality,
                    },
                    false,
                ))
            }
            "none" | "uncompressed" => Ok((Self::None, false)),
            other => Err(GehiError::invalid_input(format!(
                "Unknown compression '{other}'; expected one of: jpeg-passthrough, deflate, zstd, lzw, jpeg, none"
            ))),
        }
    }
}

/// BigTIFF output selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BigTiffMode {
    /// Automatically promote to BigTIFF only if finalized file layout exceeds 4 GiB.
    #[default]
    Auto,
    /// Always emit a BigTIFF header.
    ForceBigTiff,
    /// Enforce Classic 32-bit TIFF (errors if output exceeds 4 GiB).
    Classic,
}

/// Zero-drift pixel-aligned Plate Carrée (EPSG:4326) raster grid specification.
///
/// Uses `u64` global pixel coordinates (`256u64 << level`) to prevent 32-bit overflow at high
/// zoom levels (`z >= 23`), and snaps the GeoTransform origin to the exact outer corner of
/// `(raster_x0, raster_y0)` so there is zero sub-pixel drift.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RasterGridSpec {
    pub level: u8,
    pub global_px: u64,
    pub pixel_size: f64,
    pub raster_x0: i64,
    pub raster_x1: i64,
    pub raster_y0: i64,
    pub raster_y1: i64,
    pub width: u32,
    pub height: u32,
    pub origin_x: f64,
    pub origin_y: f64,
    /// Standard GDAL 6-element GeoTransform `[origin_x, pixel_size, 0.0, origin_y, 0.0, -pixel_size]`.
    pub geotransform: [f64; 6],
}

impl RasterGridSpec {
    /// Computes the zero-drift pixel-aligned raster grid covering `bbox` at Keyhole `level`.
    pub fn from_bbox(bbox: &BBox, level: u8) -> Result<Self> {
        if level > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {level} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }

        let global_px: u64 = (TILE_SIZE as u64) << level;
        let global_px_f = global_px as f64;
        let pixel_size = 360.0 / global_px_f;

        let raster_x0 = (((bbox.west + 180.0) / 360.0) * global_px_f).floor() as i64;
        let mut raster_x1 = (((bbox.east + 180.0) / 360.0) * global_px_f).ceil() as i64;
        if bbox.is_antimeridian_crossing() {
            raster_x1 += global_px as i64;
        }

        let raster_y0 = (((180.0 - bbox.north) / 360.0) * global_px_f).floor() as i64;
        let raster_y1 = (((180.0 - bbox.south) / 360.0) * global_px_f).ceil() as i64;

        let width_i64 = (raster_x1 - raster_x0).max(1);
        let height_i64 = (raster_y1 - raster_y0).max(1);

        let width = u32::try_from(width_i64).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Raster width {width_i64} exceeds u32::MAX at zoom {level}"
            ))
        })?;
        let height = u32::try_from(height_i64).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Raster height {height_i64} exceeds u32::MAX at zoom {level}"
            ))
        })?;

        let raster_x1 = raster_x0 + i64::from(width);
        let raster_y1 = raster_y0 + i64::from(height);

        let origin_x = (raster_x0 as f64) * pixel_size - 180.0;
        let origin_y = 180.0 - (raster_y0 as f64) * pixel_size;
        let geotransform = [origin_x, pixel_size, 0.0, origin_y, 0.0, -pixel_size];

        Ok(Self {
            level,
            global_px,
            pixel_size,
            raster_x0,
            raster_x1,
            raster_y0,
            raster_y1,
            width,
            height,
            origin_x,
            origin_y,
            geotransform,
        })
    }

    /// Computes a zero-drift raster grid covering `bbox` at Keyhole `level` with all four edges
    /// snapped outward to exact `256`-pixel Keyhole tile boundaries.
    ///
    /// Every `256x256` TIFF tile in the resulting grid maps 1-to-1 to a single Keyhole tile,
    /// enabling lossless raw-JPEG pass-through GeoTIFF output with zero sub-pixel drift.
    pub fn from_bbox_snapped_to_tiles(bbox: &BBox, level: u8) -> Result<Self> {
        if level > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Zoom level {level} exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }

        let global_px: u64 = (TILE_SIZE as u64) << level;
        let global_px_f = global_px as f64;
        let pixel_size = 360.0 / global_px_f;
        let tile_px = TILE_SIZE as i64;

        let raw_x0 = (((bbox.west + 180.0) / 360.0) * global_px_f).floor() as i64;
        let mut raw_x1 = (((bbox.east + 180.0) / 360.0) * global_px_f).ceil() as i64;
        if bbox.is_antimeridian_crossing() {
            raw_x1 += global_px as i64;
        }
        let raw_y0 = (((180.0 - bbox.north) / 360.0) * global_px_f).floor() as i64;
        let raw_y1 = (((180.0 - bbox.south) / 360.0) * global_px_f).ceil() as i64;

        let raster_x0 = raw_x0.div_euclid(tile_px) * tile_px;
        let raster_x1 =
            ((raw_x1 + tile_px - 1).div_euclid(tile_px) * tile_px).max(raster_x0 + tile_px);
        let raster_y0 = raw_y0.div_euclid(tile_px) * tile_px;
        let raster_y1 =
            ((raw_y1 + tile_px - 1).div_euclid(tile_px) * tile_px).max(raster_y0 + tile_px);

        let width_i64 = raster_x1 - raster_x0;
        let height_i64 = raster_y1 - raster_y0;

        let width = u32::try_from(width_i64).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Tile-snapped raster width {width_i64} exceeds u32::MAX at zoom {level}"
            ))
        })?;
        let height = u32::try_from(height_i64).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Tile-snapped raster height {height_i64} exceeds u32::MAX at zoom {level}"
            ))
        })?;

        let origin_x = (raster_x0 as f64) * pixel_size - 180.0;
        let origin_y = 180.0 - (raster_y0 as f64) * pixel_size;
        let geotransform = [origin_x, pixel_size, 0.0, origin_y, 0.0, -pixel_size];

        Ok(Self {
            level,
            global_px,
            pixel_size,
            raster_x0,
            raster_x1,
            raster_y0,
            raster_y1,
            width,
            height,
            origin_x,
            origin_y,
            geotransform,
        })
    }

    /// Returns `true` if this grid's origin and dimensions are exact multiples of `256` pixels,
    /// as required for 1-to-1 lossless raw-JPEG pass-through.
    pub fn is_tile_aligned(&self) -> bool {
        let tile_px = TILE_SIZE as i64;
        self.raster_x0.rem_euclid(tile_px) == 0
            && self.raster_y0.rem_euclid(tile_px) == 0
            && (self.width as usize).is_multiple_of(TILE_SIZE)
            && (self.height as usize).is_multiple_of(TILE_SIZE)
    }

    /// For a tile-aligned grid, returns the exact `(tile_col, tile_row)` TIFF block coordinates
    /// corresponding to `tile`, or `None` if the grid is not tile-aligned, the level mismatches,
    /// or the tile lies outside the grid.
    pub fn tile_block_coords(&self, tile: &KeyholeTile) -> Option<(usize, usize)> {
        if !self.is_tile_aligned() || tile.level != self.level {
            return None;
        }
        let (tile_x, tile_y) = self.tile_top_left_global_px(tile);
        if tile_x < self.raster_x0
            || tile_x >= self.raster_x1
            || tile_y < self.raster_y0
            || tile_y >= self.raster_y1
        {
            return None;
        }
        let tile_col = ((tile_x - self.raster_x0) / (TILE_SIZE as i64)) as usize;
        let tile_row = ((tile_y - self.raster_y0) / (TILE_SIZE as i64)) as usize;
        if tile_col < self.tiles_across() && tile_row < self.tiles_down() {
            Some((tile_col, tile_row))
        } else {
            None
        }
    }

    /// CRS identifier of the native Keyhole raster grid.
    pub const fn crs(&self) -> &'static str {
        "EPSG:4326"
    }

    /// Number of 256-pixel TIFF tile columns across the raster width.
    pub fn tiles_across(&self) -> usize {
        (self.width as usize).div_ceil(TILE_SIZE)
    }

    /// Number of 256-pixel TIFF tile rows (stripes) down the raster height.
    pub fn tiles_down(&self) -> usize {
        (self.height as usize).div_ceil(TILE_SIZE)
    }

    /// Global pixel coordinate `(tile_x, tile_y)` of the top-left (NW) pixel of `tile`.
    ///
    /// Automatically wraps `tile_x` by `+global_px` if the grid crosses the antimeridian and
    /// `tile` lies on the eastern wrap side.
    pub fn tile_top_left_global_px(&self, tile: &KeyholeTile) -> (i64, i64) {
        let mut tile_x = i64::from(tile.col) * (TILE_SIZE as i64);
        let num_tiles = 1i64 << tile.level;
        let tile_y = (num_tiles - 1 - i64::from(tile.row)) * (TILE_SIZE as i64);
        if tile_x + (TILE_SIZE as i64) <= self.raster_x0 {
            tile_x += self.global_px as i64;
        }
        (tile_x, tile_y)
    }

    /// Geographic `(lon, lat)` center of pixel `(px, py)` relative to this raster's top-left corner.
    pub fn pixel_center_lon_lat(&self, px: u32, py: u32) -> (f64, f64) {
        let mut lon = self.origin_x + (f64::from(px) + 0.5) * self.pixel_size;
        if lon > 180.0 {
            lon -= 360.0;
        }
        let lat = self.origin_y - (f64::from(py) + 0.5) * self.pixel_size;
        (lon, lat)
    }

    /// Returns the inclusive Keyhole `(row_min, row_max)` at `self.level` intersecting output
    /// TIFF tile stripe `stripe_row` (`0..self.tiles_down()`).
    pub fn stripe_keyhole_row_range(&self, stripe_row: usize) -> Option<(u32, u32)> {
        if stripe_row >= self.tiles_down() {
            return None;
        }
        let stripe_y0 = self.raster_y0 + (stripe_row as i64) * (TILE_SIZE as i64);
        let stripe_h =
            ((self.height as usize).saturating_sub(stripe_row * TILE_SIZE)).min(TILE_SIZE);
        if stripe_h == 0 {
            return None;
        }
        let stripe_y1_incl = stripe_y0 + (stripe_h as i64) - 1;

        let num_tiles = 1i64 << self.level;
        let max_tile_idx = num_tiles - 1;

        // Global y increases southward while Keyhole row increases northward.
        let top_tile_y = (stripe_y0 / (TILE_SIZE as i64)).clamp(0, max_tile_idx);
        let bot_tile_y = (stripe_y1_incl / (TILE_SIZE as i64)).clamp(0, max_tile_idx);

        let row_max = (max_tile_idx - top_tile_y) as u32;
        let row_min = (max_tile_idx - bot_tile_y) as u32;
        Some((row_min, row_max))
    }

    /// Exact pixel-aligned geographic bounding box covered by this raster.
    pub fn bounds(&self) -> BBox {
        let mut east = self.origin_x + f64::from(self.width) * self.pixel_size;
        if self.raster_x1 > self.global_px as i64 {
            east -= 360.0;
        } else {
            east = east.min(180.0);
        }
        let south = self.origin_y - f64::from(self.height) * self.pixel_size;
        BBox {
            west: self.origin_x,
            south,
            east,
            north: self.origin_y,
        }
    }
}

/// Configuration for [`StreamingGeoTiffWriter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeoTiffWriterOptions {
    pub compression: Compression,
    /// When `true`, writes 4-band RGBA (`ExtraSamples = UnassociatedAlpha`); when `false`, writes 3-band RGB.
    pub alpha: bool,
    pub bigtiff: BigTiffMode,
    /// When `true`, writes a sibling `.tfw` world file on [`StreamingGeoTiffWriter::finish`].
    pub world_file: bool,
}

impl Default for GeoTiffWriterOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Deflate,
            alpha: false,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
        }
    }
}

/// Summary metadata returned after atomically finalizing a GeoTIFF file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeoTiffWriteReport {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bands: usize,
    pub bytes_written: u64,
    pub geotransform: [f64; 6],
    pub crs: String,
    pub world_file_path: Option<PathBuf>,
}

/// Configuration for lossless raw-JPEG pass-through GeoTIFF output via
/// [`StreamingGeoTiffWriter::create_jpeg_passthrough`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JpegPassthroughOptions {
    pub bigtiff: BigTiffMode,
    /// When `true`, writes a sibling `.tfw` world file on [`StreamingGeoTiffWriter::finish`].
    pub world_file: bool,
    /// Expected `YCbCrSubSampling` tag (`[2, 2]` for standard 4:2:0 Keyhole JPEGs, `[2, 1]` for
    /// 4:2:2, `[1, 1]` for 4:4:4). Ignored when `is_rgb == true`.
    pub ycbcr_subsampling: [u16; 2],
    /// Set `true` when source JPEGs are RGB-coded (Adobe APP14 transform 0); `false` for standard YCbCr.
    pub is_rgb: bool,
}

impl Default for JpegPassthroughOptions {
    fn default() -> Self {
        Self {
            bigtiff: BigTiffMode::Auto,
            world_file: false,
            ycbcr_subsampling: [2, 2],
            is_rgb: false,
        }
    }
}
