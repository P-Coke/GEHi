use crate::error::{GehiError, Result};
use crate::raster::decode::{
    RgbTile, TILE_SIZE, inspect_jpeg_header, validate_and_decode_jpeg, validate_jpeg_bytes,
};
use crate::tile::{Aoi, BBox, KeyholeTile, MAX_LEVEL};
use flate2::{Compress, FlushCompress, Status};
use serde::{Deserialize, Serialize};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor, Tag,
    TagValue,
};
use tiff_writer::compress::{BlockEncodingOptions, compress_block};
use tiff_writer::{ImageBuilder, ImageHandle, JpegOptions, TiffVariant, TiffWriter, WriteOptions};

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

/// Reusable per-thread Deflate (`zlib-rs` SIMD) + TIFF Horizontal Differencing (`Predictor=2`)
/// block compressor. Reusing `flate2::Compress` avoids reallocating the zlib hash-table state
/// on every 256x256 tile.
struct DeflateTileCompressor {
    compress: Compress,
    pred_buf: Vec<u8>,
}

impl DeflateTileCompressor {
    fn new(bands: usize) -> Self {
        Self {
            compress: Compress::new(flate2::Compression::new(DEFAULT_DEFLATE_LEVEL), true),
            pred_buf: vec![0u8; TILE_SIZE * TILE_SIZE * bands],
        }
    }

    fn compress_tile(&mut self, block_pixels: &[u8], bands: usize) -> Result<Vec<u8>> {
        let expected = TILE_SIZE * TILE_SIZE * bands;
        debug_assert_eq!(block_pixels.len(), expected);
        if self.pred_buf.len() != expected {
            self.pred_buf.resize(expected, 0);
        }

        // Apply TIFF Predictor = 2 (Horizontal Differencing) per 256-pixel row.
        let row_bytes = TILE_SIZE * bands;
        for row in 0..TILE_SIZE {
            let base = row * row_bytes;
            let src_row = &block_pixels[base..base + row_bytes];
            let dst_row = &mut self.pred_buf[base..base + row_bytes];
            dst_row[..bands].copy_from_slice(&src_row[..bands]);
            for i in bands..row_bytes {
                dst_row[i] = src_row[i].wrapping_sub(src_row[i - bands]);
            }
        }

        self.compress.reset();
        let mut out = Vec::with_capacity(expected / 2 + 64);
        let mut in_pos = 0usize;
        loop {
            if out.capacity() - out.len() < 16_384 {
                out.reserve(32_768);
            }
            let before_in = self.compress.total_in();
            let status = self
                .compress
                .compress_vec(&self.pred_buf[in_pos..], &mut out, FlushCompress::Finish)
                .map_err(|e| GehiError::io(format!("Deflate tile compression failed: {e}")))?;
            in_pos += (self.compress.total_in() - before_in) as usize;
            match status {
                Status::StreamEnd => break,
                Status::Ok | Status::BufError => continue,
            }
        }
        Ok(out)
    }
}

/// Row-stripe streaming 256x256 tiled GeoTIFF writer (`O(width)` RAM).
///
/// Writes into a same-directory [`NamedTempFile`] and atomically persists to `out_path` on
/// [`Self::finish`]. If dropped before `finish()`, the partial temp file is automatically removed.
pub struct StreamingGeoTiffWriter {
    out_path: PathBuf,
    grid: RasterGridSpec,
    options: GeoTiffWriterOptions,
    bands: usize,
    writer: TiffWriter<BufWriter<NamedTempFile>>,
    handle: ImageHandle,
    stripe_buf: Vec<u8>,
    /// Populated when created via [`Self::create_jpeg_passthrough`]: `(ycbcr_subsampling, is_rgb)`.
    passthrough_cfg: Option<([u16; 2], bool)>,
    /// Cached black 256x256 JPEG tile used to fill missing slots in raw-JPEG pass-through stripes.
    passthrough_blank_jpeg: Option<Vec<u8>>,
}

impl StreamingGeoTiffWriter {
    /// Creates a new tiled EPSG:4326 GeoTIFF writer targeting `out_path`.
    pub fn create(
        out_path: impl AsRef<Path>,
        grid: RasterGridSpec,
        options: GeoTiffWriterOptions,
    ) -> Result<Self> {
        let out_path = out_path.as_ref().to_path_buf();

        if options.alpha && matches!(options.compression, Compression::Jpeg { .. }) {
            return Err(GehiError::invalid_input(
                "JPEG-in-TIFF compression does not support 4-band RGBA alpha masks; use 3-band RGB or switch to Deflate/Zstd/Lzw",
            )
            .with_hint(
                "Disable alpha (alpha=false) for JPEG compression, or use Compression::Deflate / Compression::Zstd for RGBA.",
            ));
        }

        if let Compression::Jpeg { quality } = options.compression
            && !(1..=100).contains(&quality)
        {
            return Err(GehiError::invalid_input(format!(
                "JPEG quality must be in 1..=100, got {quality}"
            )));
        }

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

        let variant = match options.bigtiff {
            BigTiffMode::Auto => TiffVariant::Auto,
            BigTiffMode::ForceBigTiff => TiffVariant::BigTiff,
            BigTiffMode::Classic => TiffVariant::Classic,
        };

        let write_opts = WriteOptions {
            byte_order: ByteOrder::LittleEndian,
            variant,
        };

        let buf_writer = BufWriter::with_capacity(1024 * 1024, temp_file);
        let mut writer = TiffWriter::new(buf_writer, write_opts)
            .map_err(|e| GehiError::io(format!("Failed to initialize TIFF writer: {e}")))?;

        let bands: usize = if options.alpha { 4 } else { 3 };
        let mut builder = ImageBuilder::new(grid.width, grid.height)
            .sample_type::<u8>()
            .samples_per_pixel(bands as u16)
            .planar_configuration(PlanarConfiguration::Chunky)
            .tiles(TILE_SIZE as u32, TILE_SIZE as u32);

        match options.compression {
            Compression::Jpeg { quality } => {
                // Interleaved 3-band JPEG-in-TIFF uses YCbCr photometric interpretation
                // (tiff-writer's jpeg-encoder accepts RGB8 input and converts to YCbCr).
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

        if options.alpha {
            builder = builder.extra_samples(vec![ExtraSample::UnassociatedAlpha]);
        }

        // Exact EPSG:4326 GeoTIFF tags.
        builder = builder
            .tag(Tag::new(
                TAG_MODEL_PIXEL_SCALE,
                TagValue::Double(vec![grid.pixel_size, grid.pixel_size, 0.0]),
            ))
            .tag(Tag::new(
                TAG_MODEL_TIEPOINT,
                TagValue::Double(vec![0.0, 0.0, 0.0, grid.origin_x, grid.origin_y, 0.0]),
            ))
            .tag(Tag::new(
                TAG_GEO_KEY_DIRECTORY,
                TagValue::Short(EPSG_4326_GEO_KEY_DIRECTORY.to_vec()),
            ));

        let handle = writer
            .add_image(builder)
            .map_err(|e| GehiError::io(format!("Failed to add GeoTIFF IFD: {e}")))?;

        Ok(Self {
            out_path,
            grid,
            options,
            bands,
            writer,
            handle,
            stripe_buf: Vec::new(),
            passthrough_cfg: None,
            passthrough_blank_jpeg: None,
        })
    }

    /// Creates a tile-aligned 256x256 GeoTIFF writer configured for **lossless raw-JPEG
    /// pass-through** (`Compression = 7 (JPEG)`, zero decode, zero re-encode).
    ///
    /// Requires `grid.is_tile_aligned()` (use [`RasterGridSpec::from_bbox_snapped_to_tiles`]).
    /// Write tiles using [`Self::write_raw_jpeg_tile_block`], [`Self::write_raw_jpeg_tiles`], or
    /// [`Self::write_raw_jpeg_tile_stripe`].
    pub fn create_jpeg_passthrough(
        out_path: impl AsRef<Path>,
        grid: RasterGridSpec,
        options: JpegPassthroughOptions,
    ) -> Result<Self> {
        if !grid.is_tile_aligned() {
            return Err(GehiError::invalid_input(format!(
                "Raw JPEG pass-through requires a 256px tile-aligned grid (got origin=({}, {}), size={}x{})",
                grid.raster_x0, grid.raster_y0, grid.width, grid.height
            ))
            .with_hint(
                "Construct the grid with RasterGridSpec::from_bbox_snapped_to_tiles(bbox, level).",
            ));
        }

        let out_path = out_path.as_ref().to_path_buf();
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

        let variant = match options.bigtiff {
            BigTiffMode::Auto => TiffVariant::Auto,
            BigTiffMode::ForceBigTiff => TiffVariant::BigTiff,
            BigTiffMode::Classic => TiffVariant::Classic,
        };

        let write_opts = WriteOptions {
            byte_order: ByteOrder::LittleEndian,
            variant,
        };

        let buf_writer = BufWriter::with_capacity(1024 * 1024, temp_file);
        let mut writer = TiffWriter::new(buf_writer, write_opts)
            .map_err(|e| GehiError::io(format!("Failed to initialize TIFF writer: {e}")))?;

        let mut builder = ImageBuilder::new(grid.width, grid.height)
            .sample_type::<u8>()
            .samples_per_pixel(3)
            .planar_configuration(PlanarConfiguration::Chunky)
            .tiles(TILE_SIZE as u32, TILE_SIZE as u32)
            .compression(tiff_core::Compression::Jpeg);

        if options.is_rgb {
            builder = builder.photometric(PhotometricInterpretation::Rgb);
        } else {
            builder = builder
                .photometric(PhotometricInterpretation::YCbCr)
                .ycbcr_subsampling(options.ycbcr_subsampling);
        }

        // Exact EPSG:4326 GeoTIFF tags.
        builder = builder
            .tag(Tag::new(
                TAG_MODEL_PIXEL_SCALE,
                TagValue::Double(vec![grid.pixel_size, grid.pixel_size, 0.0]),
            ))
            .tag(Tag::new(
                TAG_MODEL_TIEPOINT,
                TagValue::Double(vec![0.0, 0.0, 0.0, grid.origin_x, grid.origin_y, 0.0]),
            ))
            .tag(Tag::new(
                TAG_GEO_KEY_DIRECTORY,
                TagValue::Short(EPSG_4326_GEO_KEY_DIRECTORY.to_vec()),
            ));

        let handle = writer
            .add_image(builder)
            .map_err(|e| GehiError::io(format!("Failed to add raw-JPEG GeoTIFF IFD: {e}")))?;

        Ok(Self {
            out_path,
            grid,
            options: GeoTiffWriterOptions {
                compression: Compression::Jpeg { quality: 90 },
                alpha: false,
                bigtiff: options.bigtiff,
                world_file: options.world_file,
            },
            bands: 3,
            writer,
            handle,
            stripe_buf: Vec::new(),
            passthrough_cfg: Some((options.ycbcr_subsampling, options.is_rgb)),
            passthrough_blank_jpeg: None,
        })
    }

    /// Writes a pre-validated 256x256 raw Keyhole JPEG tile directly into TIFF block
    /// `(tile_col, tile_row)` with zero decode and zero re-encode.
    pub fn write_raw_jpeg_tile_block(
        &mut self,
        tile_col: usize,
        tile_row: usize,
        raw_jpeg_bytes: &[u8],
    ) -> Result<()> {
        let Some((expected_subsampling, expected_is_rgb)) = self.passthrough_cfg else {
            return Err(GehiError::invalid_input(
                "write_raw_jpeg_tile_block requires a writer created with create_jpeg_passthrough",
            ));
        };

        let tiles_across = self.grid.tiles_across();
        let tiles_down = self.grid.tiles_down();
        if tile_col >= tiles_across || tile_row >= tiles_down {
            return Err(GehiError::invalid_input(format!(
                "TIFF tile block ({tile_col}, {tile_row}) out of bounds ({tiles_across}x{tiles_down})"
            )));
        }

        let trimmed = validate_jpeg_bytes(raw_jpeg_bytes)?;
        let hdr = inspect_jpeg_header(trimmed)?;
        if usize::from(hdr.width) != TILE_SIZE || usize::from(hdr.height) != TILE_SIZE {
            return Err(GehiError::protocol(format!(
                "Raw JPEG pass-through requires {TILE_SIZE}x{TILE_SIZE} tiles, got {}x{}",
                hdr.width, hdr.height
            )));
        }
        let block_index = tile_row * tiles_across + tile_col;
        let compatible = hdr.components == 3
            && hdr.is_rgb == expected_is_rgb
            && (expected_is_rgb || hdr.ycbcr_subsampling == expected_subsampling);

        if compatible {
            return self
                .writer
                .write_block_raw(&self.handle, block_index, trimmed)
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to write raw JPEG block {block_index} ({tile_col},{tile_row}): {e}"
                    ))
                });
        }

        if expected_is_rgb {
            return Err(GehiError::invalid_input(format!(
                "Raw JPEG colorspace mismatch: tile components={}, is_rgb={}, writer expects RGB-coded 3-component JPEG",
                hdr.components, hdr.is_rgb
            )));
        }

        // Graceful per-tile transcode for grayscale or mixed-subsampling tiles inside a
        // YCbCr raw-JPEG pass-through GeoTIFF so mixed imagery never crashes the export.
        let rgb = validate_and_decode_jpeg(trimmed)?;
        let jpeg_opts = JpegOptions { quality: 90 };
        let transcoded = compress_block(
            &rgb.data,
            BlockEncodingOptions {
                byte_order: ByteOrder::LittleEndian,
                compression: tiff_core::Compression::Jpeg,
                predictor: Predictor::None,
                samples_per_pixel: 3,
                row_width_pixels: TILE_SIZE,
                jpeg_options: Some(&jpeg_opts),
                jpeg_sampling: Some(expected_subsampling),
                deflate_level: None,
            },
            0,
        )
        .map_err(|e| {
            GehiError::io(format!(
                "Failed to transcode incompatible JPEG tile at ({tile_col},{tile_row}): {e}"
            ))
        })?;
        self.writer
            .write_block_raw(&self.handle, block_index, &transcoded)
            .map_err(|e| {
                GehiError::io(format!(
                    "Failed to write transcoded JPEG block {block_index} ({tile_col},{tile_row}): {e}"
                ))
            })
    }

    /// Writes a batch of `(KeyholeTile, raw_jpeg_bytes)` directly into their exact 1-to-1 TIFF
    /// blocks without decoding or re-encoding. Returns the number of tiles written.
    pub fn write_raw_jpeg_tiles(&mut self, tiles: &[(KeyholeTile, &[u8])]) -> Result<usize> {
        let mut written = 0usize;
        for (tile, raw_jpeg) in tiles {
            let Some((tile_col, tile_row)) = self.grid.tile_block_coords(tile) else {
                continue;
            };
            self.write_raw_jpeg_tile_block(tile_col, tile_row, raw_jpeg)?;
            written += 1;
        }
        Ok(written)
    }

    /// Writes one 256-pixel-tall horizontal stripe (`stripe_row` in `0..grid.tiles_down()`) of
    /// raw Keyhole JPEG tiles directly into the GeoTIFF with zero decode and zero re-encode.
    ///
    /// Any missing tile column in the stripe is filled with a cached black 256x256 JPEG matching
    /// the IFD's subsampling so GDAL/QGIS reads every tile cleanly.
    pub fn write_raw_jpeg_tile_stripe(
        &mut self,
        stripe_row: usize,
        tiles: &[(KeyholeTile, &[u8])],
    ) -> Result<usize> {
        let Some((expected_subsampling, expected_is_rgb)) = self.passthrough_cfg else {
            return Err(GehiError::invalid_input(
                "write_raw_jpeg_tile_stripe requires a writer created with create_jpeg_passthrough",
            ));
        };
        let tiles_down = self.grid.tiles_down();
        if stripe_row >= tiles_down {
            return Err(GehiError::invalid_input(format!(
                "stripe_row {stripe_row} out of range (tiles_down={tiles_down})"
            )));
        }
        let tiles_across = self.grid.tiles_across();
        let mut written_cols = vec![false; tiles_across];
        let mut written = 0usize;

        for (tile, raw_jpeg) in tiles {
            let Some((tile_col, tile_row)) = self.grid.tile_block_coords(tile) else {
                continue;
            };
            if tile_row != stripe_row {
                continue;
            }
            self.write_raw_jpeg_tile_block(tile_col, tile_row, raw_jpeg)?;
            written_cols[tile_col] = true;
            written += 1;
        }

        if written_cols.iter().any(|&w| !w) {
            if self.passthrough_blank_jpeg.is_none() {
                if expected_is_rgb {
                    return Err(GehiError::invalid_input(
                        "Cannot synthesize missing RGB-coded JPEG tile for sparse raw-JPEG stripe",
                    ));
                }
                let black = vec![0u8; TILE_SIZE * TILE_SIZE * 3];
                let jpeg_opts = JpegOptions { quality: 75 };
                let blank = compress_block(
                    &black,
                    BlockEncodingOptions {
                        byte_order: ByteOrder::LittleEndian,
                        compression: tiff_core::Compression::Jpeg,
                        predictor: Predictor::None,
                        samples_per_pixel: 3,
                        row_width_pixels: TILE_SIZE,
                        jpeg_options: Some(&jpeg_opts),
                        jpeg_sampling: Some(expected_subsampling),
                        deflate_level: None,
                    },
                    0,
                )
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to synthesize blank pass-through JPEG tile: {e}"
                    ))
                })?;
                self.passthrough_blank_jpeg = Some(blank);
            }
            let blank = self
                .passthrough_blank_jpeg
                .as_deref()
                .expect("blank JPEG tile initialized above");
            for (tile_col, &was_written) in written_cols.iter().enumerate() {
                if !was_written {
                    let block_index = stripe_row * tiles_across + tile_col;
                    self.writer
                        .write_block_raw(&self.handle, block_index, blank)
                        .map_err(|e| {
                            GehiError::io(format!(
                                "Failed to write blank raw JPEG block {block_index} ({tile_col},{stripe_row}): {e}"
                            ))
                        })?;
                }
            }
        }

        Ok(written)
    }

    pub fn grid(&self) -> &RasterGridSpec {
        &self.grid
    }

    pub fn bands(&self) -> usize {
        self.bands
    }

    /// Writes a single `256 x 256 x bands` TIFF tile block at `(tile_col, tile_row)`.
    pub fn write_tile_block(
        &mut self,
        tile_col: usize,
        tile_row: usize,
        block_pixels: &[u8],
    ) -> Result<()> {
        let tiles_across = self.grid.tiles_across();
        let tiles_down = self.grid.tiles_down();
        if tile_col >= tiles_across || tile_row >= tiles_down {
            return Err(GehiError::invalid_input(format!(
                "TIFF tile block ({tile_col}, {tile_row}) out of bounds ({tiles_across}x{tiles_down})"
            )));
        }
        let expected = TILE_SIZE * TILE_SIZE * self.bands;
        if block_pixels.len() != expected {
            return Err(GehiError::invalid_input(format!(
                "TIFF tile block requires {expected} bytes, got {}",
                block_pixels.len()
            )));
        }
        let block_index = tile_row * tiles_across + tile_col;
        if matches!(self.options.compression, Compression::Deflate) {
            let mut comp = DeflateTileCompressor::new(self.bands);
            let compressed = comp.compress_tile(block_pixels, self.bands)?;
            self.writer
                .write_block_raw(&self.handle, block_index, &compressed)
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to write GeoTIFF block {block_index} ({tile_col},{tile_row}): {e}"
                    ))
                })
        } else {
            self.writer
                .write_block(&self.handle, block_index, block_pixels)
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to write GeoTIFF block {block_index} ({tile_col},{tile_row}): {e}"
                    ))
                })
        }
    }

    /// Composites one 256-pixel-tall horizontal stripe (`stripe_row` in `0..grid.tiles_down()`)
    /// from the supplied Keyhole tiles intersecting that stripe, optionally clips pixels outside
    /// `clip_aoi` (setting alpha=0 / RGB=0), and streams out all `256x256` TIFF blocks for the
    /// stripe in `O(width)` memory.
    pub fn write_stripe_from_tiles(
        &mut self,
        stripe_row: usize,
        tiles: &[(KeyholeTile, &RgbTile)],
        clip_aoi: Option<&Aoi>,
    ) -> Result<()> {
        let tiles_down = self.grid.tiles_down();
        if stripe_row >= tiles_down {
            return Err(GehiError::invalid_input(format!(
                "stripe_row {stripe_row} out of range (tiles_down={tiles_down})"
            )));
        }

        let width = self.grid.width as usize;
        let stripe_h =
            ((self.grid.height as usize).saturating_sub(stripe_row * TILE_SIZE)).min(TILE_SIZE);
        let stripe_y0 = self.grid.raster_y0 + (stripe_row as i64) * (TILE_SIZE as i64);
        let stripe_y1 = stripe_y0 + (stripe_h as i64);
        let bands = self.bands;

        // O(width) reusable row-stripe buffer: width * stripe_h * bands bytes (zero-initialized -> alpha=0 for missing).
        let stripe_len = width
            .checked_mul(stripe_h)
            .and_then(|v| v.checked_mul(bands))
            .ok_or_else(|| GehiError::budget_exceeded("GeoTIFF stripe buffer size overflow"))?;
        if (stripe_len as u64) > DEFAULT_MAX_RASTER_BYTES {
            return Err(GehiError::budget_exceeded(format!(
                "GeoTIFF stripe buffer requires {stripe_len} bytes, exceeding safety limit ({DEFAULT_MAX_RASTER_BYTES} bytes)"
            )));
        }
        if self.stripe_buf.len() != stripe_len {
            self.stripe_buf.resize(stripe_len, 0);
        }
        self.stripe_buf.fill(0);

        for (tile, rgb) in tiles {
            if tile.level != self.grid.level {
                return Err(GehiError::invalid_input(format!(
                    "Tile {} level {} does not match raster grid level {}",
                    tile.path, tile.level, self.grid.level
                )));
            }
            let (tile_x, tile_y) = self.grid.tile_top_left_global_px(tile);
            let ox0 = tile_x.max(self.grid.raster_x0);
            let ox1 = (tile_x + TILE_SIZE as i64).min(self.grid.raster_x1);
            let oy0 = tile_y.max(stripe_y0);
            let oy1 = (tile_y + TILE_SIZE as i64).min(stripe_y1);

            if ox0 >= ox1 || oy0 >= oy1 {
                continue;
            }

            let src_x0 = (ox0 - tile_x) as usize;
            let dst_x0 = (ox0 - self.grid.raster_x0) as usize;
            let copy_w = (ox1 - ox0) as usize;

            for gy in oy0..oy1 {
                let src_y = (gy - tile_y) as usize;
                let dst_y = (gy - stripe_y0) as usize;
                let src_row_base = (src_y * TILE_SIZE + src_x0) * 3;
                let dst_row_base = (dst_y * width + dst_x0) * bands;

                if bands == 3 {
                    let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                    self.stripe_buf[dst_row_base..dst_row_base + copy_w * 3]
                        .copy_from_slice(src_slice);
                } else {
                    let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                    let dst_slice = &mut self.stripe_buf[dst_row_base..dst_row_base + copy_w * 4];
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

        if let Some(aoi) = clip_aoi {
            let py_base = (stripe_row * TILE_SIZE) as u32;
            for local_y in 0..stripe_h {
                let py = py_base + (local_y as u32);
                let row_off = local_y * width * bands;
                for px in 0..width {
                    let idx = row_off + px * bands;
                    if bands == 4 && self.stripe_buf[idx + 3] == 0 {
                        continue;
                    }
                    let (lon, lat) = self.grid.pixel_center_lon_lat(px as u32, py);
                    if !aoi.contains_point(lon, lat) {
                        self.stripe_buf[idx] = 0;
                        self.stripe_buf[idx + 1] = 0;
                        self.stripe_buf[idx + 2] = 0;
                        if bands == 4 {
                            self.stripe_buf[idx + 3] = 0;
                        }
                    }
                }
            }
        }

        let tiles_across = self.grid.tiles_across();
        let stripe_slice = &self.stripe_buf[..stripe_len];

        if tiles_across >= 2 && !matches!(self.options.compression, Compression::None) {
            // Compress all TIFF tile blocks in this stripe in parallel across CPU cores, then
            // write the pre-compressed payloads sequentially via `write_block_raw`.
            let jpeg_opts = match self.options.compression {
                Compression::Jpeg { quality } => Some(JpegOptions { quality }),
                _ => None,
            };
            let (tiff_comp, predictor, jpeg_sampling, deflate_level) =
                match self.options.compression {
                    Compression::Jpeg { .. } => (
                        tiff_core::Compression::Jpeg,
                        Predictor::None,
                        Some([2u16, 2u16]),
                        None,
                    ),
                    Compression::Deflate => (
                        tiff_core::Compression::Deflate,
                        Predictor::Horizontal,
                        None,
                        Some(DEFAULT_DEFLATE_LEVEL),
                    ),
                    Compression::Zstd => (
                        tiff_core::Compression::Zstd,
                        Predictor::Horizontal,
                        None,
                        None,
                    ),
                    Compression::Lzw => (
                        tiff_core::Compression::Lzw,
                        Predictor::Horizontal,
                        None,
                        None,
                    ),
                    Compression::None => unreachable!(),
                };

            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 16)
                .min(tiles_across);
            let chunk_size = tiles_across.div_ceil(workers);

            type CompressedBlockChunk = Result<Vec<(usize, Vec<u8>)>>;
            let chunk_results: Vec<CompressedBlockChunk> = std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for worker_idx in 0..workers {
                    let tx_start = worker_idx * chunk_size;
                    if tx_start >= tiles_across {
                        break;
                    }
                    let tx_end = (tx_start + chunk_size).min(tiles_across);
                    let jpeg_opts_ref = jpeg_opts.as_ref();

                    handles.push(scope.spawn(move || {
                        let mut local_block = vec![0u8; TILE_SIZE * TILE_SIZE * bands];
                        let mut deflate_comp = if matches!(tiff_comp, tiff_core::Compression::Deflate)
                        {
                            Some(DeflateTileCompressor::new(bands))
                        } else {
                            None
                        };
                        let mut encoded = Vec::with_capacity(tx_end - tx_start);
                        for tx in tx_start..tx_end {
                            let x_off = tx * TILE_SIZE;
                            let block_w = (width - x_off).min(TILE_SIZE);
                            let row_bytes = block_w * bands;
                            if block_w < TILE_SIZE || stripe_h < TILE_SIZE {
                                local_block.fill(0);
                            }
                            for local_y in 0..stripe_h {
                                let src_off = (local_y * width + x_off) * bands;
                                let dst_off = local_y * TILE_SIZE * bands;
                                local_block[dst_off..dst_off + row_bytes]
                                    .copy_from_slice(&stripe_slice[src_off..src_off + row_bytes]);
                            }
                            let block_index = stripe_row * tiles_across + tx;
                            let compressed = if let Some(comp) = deflate_comp.as_mut() {
                                comp.compress_tile(&local_block, bands)?
                            } else {
                                compress_block(
                                    &local_block,
                                    BlockEncodingOptions {
                                        byte_order: ByteOrder::LittleEndian,
                                        compression: tiff_comp,
                                        predictor,
                                        samples_per_pixel: bands as u16,
                                        row_width_pixels: TILE_SIZE,
                                        jpeg_options: jpeg_opts_ref,
                                        jpeg_sampling,
                                        deflate_level,
                                    },
                                    block_index,
                                )
                                .map_err(|e| {
                                    GehiError::io(format!(
                                        "Failed to compress GeoTIFF block {block_index} ({tx},{stripe_row}): {e}"
                                    ))
                                })?
                            };
                            encoded.push((block_index, compressed));
                        }
                        Ok(encoded)
                    }));
                }

                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err(GehiError::io("GeoTIFF block compression worker panicked"))
                        })
                    })
                    .collect()
            });

            for chunk in chunk_results {
                for (block_index, compressed) in chunk? {
                    self.writer
                        .write_block_raw(&self.handle, block_index, &compressed)
                        .map_err(|e| {
                            GehiError::io(format!(
                                "Failed to write GeoTIFF block {block_index}: {e}"
                            ))
                        })?;
                }
            }
        } else {
            let mut block_buf = vec![0u8; TILE_SIZE * TILE_SIZE * bands];
            let mut deflate_comp = if matches!(self.options.compression, Compression::Deflate) {
                Some(DeflateTileCompressor::new(bands))
            } else {
                None
            };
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
                        .copy_from_slice(&stripe_slice[src_off..src_off + row_bytes]);
                }

                let block_index = stripe_row * tiles_across + tx;
                if let Some(comp) = deflate_comp.as_mut() {
                    let compressed = comp.compress_tile(&block_buf, bands)?;
                    self.writer
                        .write_block_raw(&self.handle, block_index, &compressed)
                        .map_err(|e| {
                            GehiError::io(format!(
                                "Failed to write GeoTIFF block {block_index} ({tx},{stripe_row}): {e}"
                            ))
                        })?;
                } else {
                    self.writer
                        .write_block(&self.handle, block_index, &block_buf)
                        .map_err(|e| {
                            GehiError::io(format!(
                                "Failed to write GeoTIFF block {block_index} ({tx},{stripe_row}): {e}"
                            ))
                        })?;
                }
            }
        }

        Ok(())
    }

    /// Finalizes the TIFF IFD/header, flushes and fsyncs the temp file, atomically persists it to
    /// `out_path` (overwriting if it exists), and optionally emits a sibling `.tfw` world file.
    pub fn finish(self) -> Result<GeoTiffWriteReport> {
        self.finish_with_overwrite(true)
    }

    /// Finalizes the TIFF IFD/header and atomically persists it to `out_path`.
    /// When `overwrite == false`, uses `persist_noclobber` to guarantee no TOCTOU overwrite.
    pub fn finish_with_overwrite(self, overwrite: bool) -> Result<GeoTiffWriteReport> {
        let buf_writer = self
            .writer
            .finish()
            .map_err(|e| GehiError::io(format!("Failed to finalize GeoTIFF: {e}")))?;

        let temp_file = buf_writer
            .into_inner()
            .map_err(|e| GehiError::io(format!("Failed to flush GeoTIFF buffer: {}", e.error())))?;

        temp_file
            .as_file()
            .sync_all()
            .map_err(|e| GehiError::io(format!("Failed to sync GeoTIFF temp file: {e}")))?;

        let bytes_written = temp_file.as_file().metadata().map(|m| m.len()).unwrap_or(0);

        persist_named_temp(temp_file, &self.out_path, overwrite, "GeoTIFF")?;

        let world_file_path = if self.options.world_file {
            Some(write_world_file_with_overwrite(
                &self.out_path,
                &self.grid,
                overwrite,
            )?)
        } else {
            None
        };

        Ok(GeoTiffWriteReport {
            path: self.out_path,
            width: self.grid.width,
            height: self.grid.height,
            bands: self.bands,
            bytes_written,
            geotransform: self.grid.geotransform,
            crs: self.grid.crs().to_string(),
            world_file_path,
        })
    }
}

fn persist_named_temp(tmp: NamedTempFile, dest: &Path, overwrite: bool, label: &str) -> Result<()> {
    if overwrite {
        tmp.persist(dest).map_err(|e| {
            GehiError::io(format!(
                "Failed to atomically persist {label} to '{}': {}",
                dest.display(),
                e.error
            ))
        })?;
    } else {
        tmp.persist_noclobber(dest).map_err(|e| {
            if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                GehiError::invalid_input(format!(
                    "Refusing to overwrite existing {label} file '{}'",
                    dest.display()
                ))
                .with_hint("Pass overwrite=true (or --overwrite) to replace existing output files.")
            } else {
                GehiError::io(format!(
                    "Failed to atomically persist {label} to '{}': {}",
                    dest.display(),
                    e.error
                ))
            }
        })?;
    }
    Ok(())
}

/// Writes an Esri `.tfw` world file alongside `tif_path`.
///
/// World file lines 5 and 6 specify the **center** of the upper-left pixel per the Esri/GDAL
/// world file specification (`origin_x + 0.5 * pixel_size`, `origin_y - 0.5 * pixel_size`).
pub fn write_world_file(tif_path: impl AsRef<Path>, grid: &RasterGridSpec) -> Result<PathBuf> {
    write_world_file_with_overwrite(tif_path, grid, true)
}

/// Writes an Esri `.tfw` world file alongside `tif_path` with explicit overwrite semantics.
pub fn write_world_file_with_overwrite(
    tif_path: impl AsRef<Path>,
    grid: &RasterGridSpec,
    overwrite: bool,
) -> Result<PathBuf> {
    write_world_file_from_geotransform(tif_path, &grid.geotransform, overwrite)
}

/// Writes an Esri `.tfw` world file directly from a 6-element GDAL GeoTransform
/// `[origin_x, px_w, rot_x, origin_y, rot_y, px_h]`.
pub fn write_world_file_from_geotransform(
    tif_path: impl AsRef<Path>,
    gt: &[f64; 6],
    overwrite: bool,
) -> Result<PathBuf> {
    let tfw_path = tif_path.as_ref().with_extension("tfw");
    let center_x = gt[0] + 0.5 * gt[1] + 0.5 * gt[2];
    let center_y = gt[3] + 0.5 * gt[4] + 0.5 * gt[5];
    let contents = format!(
        "{:.15}\n{:.15}\n{:.15}\n{:.15}\n{:.15}\n{:.15}\n",
        gt[1], gt[4], gt[2], gt[5], center_x, center_y
    );

    let parent_dir = match tfw_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let mut tmp = NamedTempFile::new_in(&parent_dir)?;
    std::io::Write::write_all(&mut tmp, contents.as_bytes())?;
    tmp.as_file().sync_all()?;
    persist_named_temp(tmp, &tfw_path, overwrite, "world file")?;
    Ok(tfw_path)
}

/// Downsamples an interleaved RGB8 or RGBA8 buffer so its longest edge is at most `max_edge`
/// pixels (default e.g. `1024`) and writes it atomically as a PNG preview image.
///
/// Returns the written preview `(width, height)`.
pub fn write_preview_png(
    out_path: impl AsRef<Path>,
    pixels: &[u8],
    width: u32,
    height: u32,
    bands: usize,
    max_edge: u32,
) -> Result<(u32, u32)> {
    write_preview_png_with_overwrite(out_path, pixels, width, height, bands, max_edge, true)
}

/// Downsamples an interleaved RGB8 or RGBA8 buffer and writes it atomically as a PNG preview image
/// with explicit `overwrite` semantics (`persist_noclobber` when `overwrite == false`).
pub fn write_preview_png_with_overwrite(
    out_path: impl AsRef<Path>,
    pixels: &[u8],
    width: u32,
    height: u32,
    bands: usize,
    max_edge: u32,
    overwrite: bool,
) -> Result<(u32, u32)> {
    if width == 0 || height == 0 || max_edge == 0 {
        return Err(GehiError::invalid_input(
            "write_preview_png requires positive width, height, and max_edge",
        ));
    }
    if bands != 3 && bands != 4 {
        return Err(GehiError::invalid_input(format!(
            "write_preview_png supports 3 (RGB) or 4 (RGBA) bands, got {bands}"
        )));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(bands))
        .ok_or_else(|| GehiError::budget_exceeded("Preview pixel buffer size overflow"))?;
    if pixels.len() != expected {
        return Err(GehiError::invalid_input(format!(
            "Expected {expected} pixel bytes for {width}x{height}x{bands}, got {}",
            pixels.len()
        )));
    }

    let longest = width.max(height);
    let (dst_w, dst_h) = if longest <= max_edge {
        (width, height)
    } else {
        let scale = f64::from(max_edge) / f64::from(longest);
        (
            ((f64::from(width) * scale).round() as u32).max(1),
            ((f64::from(height) * scale).round() as u32).max(1),
        )
    };

    let dst_pixels: Vec<u8> = if dst_w == width && dst_h == height {
        pixels.to_vec()
    } else {
        downsample_bilinear(
            pixels,
            width as usize,
            height as usize,
            dst_w as usize,
            dst_h as usize,
            bands,
        )
    };

    let out_path = out_path.as_ref();
    let parent_dir = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let tmp = NamedTempFile::new_in(&parent_dir)?;
    {
        let mut encoder = png::Encoder::new(BufWriter::new(tmp.as_file()), dst_w, dst_h);
        encoder.set_color(if bands == 4 {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| GehiError::io(format!("PNG preview header write failed: {e}")))?;
        writer
            .write_image_data(&dst_pixels)
            .map_err(|e| GehiError::io(format!("PNG preview image write failed: {e}")))?;
        writer
            .finish()
            .map_err(|e| GehiError::io(format!("PNG preview finalize failed: {e}")))?;
    }
    tmp.as_file().sync_all()?;
    persist_named_temp(tmp, out_path, overwrite, "preview PNG")?;

    Ok((dst_w, dst_h))
}

fn downsample_bilinear(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    bands: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; dst_w * dst_h * bands];
    let scale_x = src_w as f64 / dst_w as f64;
    let scale_y = src_h as f64 / dst_h as f64;
    let max_x = (src_w - 1) as f64;
    let max_y = (src_h - 1) as f64;

    for dy in 0..dst_h {
        let fy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = fy - (y0 as f64);

        for dx in 0..dst_w {
            let fx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = fx - (x0 as f64);

            let i00 = (y0 * src_w + x0) * bands;
            let i10 = (y0 * src_w + x1) * bands;
            let i01 = (y1 * src_w + x0) * bands;
            let i11 = (y1 * src_w + x1) * bands;
            let out_idx = (dy * dst_w + dx) * bands;

            for c in 0..bands {
                let top = src[i00 + c] as f64 * (1.0 - wx) + src[i10 + c] as f64 * wx;
                let bot = src[i01 + c] as f64 * (1.0 - wx) + src[i11 + c] as f64 * wx;
                dst[out_idx + c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

/// Discovers an external `gdalwarp` binary from `explicit_bin`, the `GDALWARP_BIN` environment
/// variable, `PATH`, or `CONDA_PREFIX`.
pub fn discover_gdalwarp(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit_bin {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        return None;
    }

    if let Some(env_bin) = std::env::var_os("GDALWARP_BIN")
        && !env_bin.is_empty()
    {
        let candidate = PathBuf::from(env_bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let exe_name = if cfg!(windows) {
        "gdalwarp.exe"
    } else {
        "gdalwarp"
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(conda_prefix) = std::env::var_os("CONDA_PREFIX") {
        let base = PathBuf::from(conda_prefix);
        for rel in [
            Path::new("Library").join("bin").join(exe_name),
            Path::new("bin").join(exe_name),
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Validates that `target_crs` is a safe CRS identifier (e.g. `EPSG:3857`, `ESRI:54009`, `OGC:CRS84`,
/// `WGS84`) and cannot inject CLI flags into `gdalwarp`.
fn validate_target_crs(target_crs: &str) -> Result<&str> {
    let trimmed = target_crs.trim();
    if trimmed.is_empty() {
        return Err(GehiError::invalid_input("target_crs cannot be empty"));
    }
    if trimmed.starts_with('-') {
        return Err(GehiError::invalid_input(format!(
            "Invalid target_crs '{trimmed}': must not start with '-'"
        )));
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(GehiError::invalid_input(format!(
            "Invalid target_crs '{trimmed}': must not contain whitespace or control characters"
        )));
    }

    if matches!(
        trimmed.to_ascii_uppercase().as_str(),
        "WGS84" | "NAD83" | "NAD27" | "CRS84"
    ) {
        return Ok(trimmed);
    }

    let Some((authority, code)) = trimmed.split_once(':') else {
        return Err(GehiError::invalid_input(format!(
            "Invalid target_crs '{trimmed}': expected AUTHORITY:CODE format such as 'EPSG:3857' or 'ESRI:54009'"
        )));
    };

    let valid_authority = (2..=16).contains(&authority.len())
        && authority.as_bytes()[0].is_ascii_alphabetic()
        && authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let valid_code =
        if authority.eq_ignore_ascii_case("EPSG") || authority.eq_ignore_ascii_case("ESRI") {
            (1..=10).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit())
        } else {
            (1..=32).contains(&code.len())
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        };

    if !valid_authority || !valid_code {
        return Err(GehiError::invalid_input(format!(
            "Invalid target_crs '{trimmed}': expected safe CRS code such as 'EPSG:3857' or 'ESRI:54009'"
        )));
    }

    Ok(trimmed)
}

fn validate_safe_cli_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.starts_with('-')
        || path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('-'))
    {
        return Err(GehiError::invalid_input(format!(
            "Invalid {label} path '{}': paths starting with '-' are rejected for gdalwarp safety",
            path.display()
        )));
    }
    Ok(())
}

/// Reprojects an existing GeoTIFF (`src_tif`) to `target_crs` (e.g. `"EPSG:3857"`, `"EPSG:32650"`)
/// using an external `gdalwarp` binary.
pub fn reproject_with_gdalwarp(
    src_tif: impl AsRef<Path>,
    dst_tif: impl AsRef<Path>,
    target_crs: &str,
    gdalwarp_bin: Option<&Path>,
) -> Result<PathBuf> {
    let src_tif = src_tif.as_ref();
    let dst_tif = dst_tif.as_ref();

    let target_crs = validate_target_crs(target_crs)?;
    validate_safe_cli_path(src_tif, "src_tif")?;
    validate_safe_cli_path(dst_tif, "dst_tif")?;

    if !src_tif.is_file() {
        return Err(GehiError::io(format!(
            "Source GeoTIFF does not exist: '{}'",
            src_tif.display()
        )));
    }

    let bin = discover_gdalwarp(gdalwarp_bin).ok_or_else(|| {
        GehiError::io("gdalwarp binary not found in PATH, GDALWARP_BIN, or CONDA_PREFIX").with_hint(
            "Install GDAL, set GDALWARP_BIN, or pass an explicit gdalwarp path to reproject_with_gdalwarp.",
        )
    })?;

    if let Some(parent) = dst_tif.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    // Write to a sibling temp path then rename so interrupted warps never leave corrupt output.
    let parent_dir = match dst_tif.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let tmp_file = NamedTempFile::new_in(parent_dir)?;
    let tmp_path = tmp_file.into_temp_path();
    let tmp_path_buf = tmp_path.to_path_buf();

    let output = Command::new(&bin)
        .arg("-of")
        .arg("GTiff")
        .arg("-t_srs")
        .arg(target_crs)
        .arg("-r")
        .arg("bilinear")
        .arg("-co")
        .arg("TILED=YES")
        .arg("-co")
        .arg("COMPRESS=DEFLATE")
        .arg("-overwrite")
        .arg(src_tif)
        .arg(&tmp_path_buf)
        .output()
        .map_err(|e| GehiError::io(format!("Failed to spawn gdalwarp '{}': {e}", bin.display())))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GehiError::io(format!(
            "gdalwarp exited with status {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    tmp_path.persist(dst_tif).map_err(|e| {
        GehiError::io(format!(
            "Failed to persist reprojected GeoTIFF '{}': {}",
            dst_tif.display(),
            e.error
        ))
    })?;

    Ok(dst_tif.to_path_buf())
}

/// Actual on-disk GeoTIFF dimensions, geotransform, and extent read back after `gdalwarp`.
#[derive(Debug, Clone, PartialEq)]
pub struct GeoTiffMetadata {
    pub width: u32,
    pub height: u32,
    pub geotransform: [f64; 6],
    pub bounds: BBox,
}

/// Reads the actual width, height, geotransform, and bounding box from a finalized GeoTIFF on disk.
///
/// Prefers `gdalinfo -json` (if available alongside `gdalwarp_bin` or on `PATH` / `CONDA_PREFIX`),
/// and falls back to parsing the Classic/BigTIFF IFD header tags directly in pure Rust.
pub fn inspect_geotiff_metadata(
    tif_path: impl AsRef<Path>,
    gdalwarp_bin: Option<&Path>,
) -> Result<GeoTiffMetadata> {
    let tif_path = tif_path.as_ref();
    if let Some(gdalinfo) = discover_gdalinfo(gdalwarp_bin)
        && let Ok(meta) = inspect_via_gdalinfo(&gdalinfo, tif_path)
    {
        return Ok(meta);
    }
    inspect_via_tiff_header(tif_path)
}

fn discover_gdalinfo(explicit_gdalwarp: Option<&Path>) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "gdalinfo.exe"
    } else {
        "gdalinfo"
    };
    if let Some(gw) = explicit_gdalwarp
        && let Some(dir) = gw.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(conda_prefix) = std::env::var_os("CONDA_PREFIX") {
        let base = PathBuf::from(conda_prefix);
        for rel in [
            Path::new("Library").join("bin").join(exe_name),
            Path::new("bin").join(exe_name),
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn inspect_via_gdalinfo(gdalinfo_bin: &Path, tif_path: &Path) -> Result<GeoTiffMetadata> {
    validate_safe_cli_path(tif_path, "tif_path")?;
    let output = Command::new(gdalinfo_bin)
        .arg("-json")
        .arg(tif_path)
        .output()
        .map_err(|e| GehiError::io(format!("Failed to run gdalinfo: {e}")))?;
    if !output.status.success() {
        return Err(GehiError::io("gdalinfo exited with non-zero status"));
    }
    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| GehiError::io(format!("Failed to parse gdalinfo JSON: {e}")))?;

    let size = json
        .get("size")
        .and_then(|v| v.as_array())
        .ok_or_else(|| GehiError::io("gdalinfo JSON missing 'size'"))?;
    let width = size
        .first()
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| GehiError::io("gdalinfo JSON invalid width"))?;
    let height = size
        .get(1)
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| GehiError::io("gdalinfo JSON invalid height"))?;

    let gt_arr = json
        .get("geoTransform")
        .and_then(|v| v.as_array())
        .ok_or_else(|| GehiError::io("gdalinfo JSON missing 'geoTransform'"))?;
    if gt_arr.len() != 6 {
        return Err(GehiError::io("gdalinfo JSON geoTransform length != 6"));
    }
    let mut geotransform = [0.0f64; 6];
    for (i, v) in gt_arr.iter().enumerate() {
        geotransform[i] = v
            .as_f64()
            .ok_or_else(|| GehiError::io("gdalinfo JSON non-numeric geoTransform entry"))?;
    }

    let bounds = bounds_from_geotransform(width, height, &geotransform);
    Ok(GeoTiffMetadata {
        width,
        height,
        geotransform,
        bounds,
    })
}

fn bounds_from_geotransform(width: u32, height: u32, gt: &[f64; 6]) -> BBox {
    let w = f64::from(width);
    let h = f64::from(height);
    let corners = [
        (gt[0], gt[3]),
        (gt[0] + w * gt[1], gt[3] + w * gt[4]),
        (gt[0] + h * gt[2], gt[3] + h * gt[5]),
        (gt[0] + w * gt[1] + h * gt[2], gt[3] + w * gt[4] + h * gt[5]),
    ];
    let west = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
    let east = corners
        .iter()
        .map(|c| c.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let south = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
    let north = corners
        .iter()
        .map(|c| c.1)
        .fold(f64::NEG_INFINITY, f64::max);
    BBox {
        west,
        south,
        east,
        north,
    }
}

/// Pure-Rust Classic/BigTIFF IFD reader for `ImageWidth`, `ImageLength`, `ModelPixelScaleTag`,
/// and `ModelTiepointTag` as a zero-dependency fallback when `gdalinfo` is absent.
fn inspect_via_tiff_header(tif_path: &Path) -> Result<GeoTiffMetadata> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(tif_path).map_err(|e| {
        GehiError::io(format!(
            "Failed to open GeoTIFF '{}' for metadata inspection: {e}",
            tif_path.display()
        ))
    })?;

    let mut hdr = [0u8; 16];
    file.read_exact(&mut hdr[..8])?;
    let le = match &hdr[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err(GehiError::io("Not a valid TIFF header")),
    };
    let read_u16 = |b: &[u8]| -> u16 {
        if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }
    };
    let read_u32 = |b: &[u8]| -> u32 {
        if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        }
    };
    let read_u64 = |b: &[u8]| -> u64 {
        if le {
            u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        } else {
            u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        }
    };
    let read_f64 = |b: &[u8]| -> f64 {
        if le {
            f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        } else {
            f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        }
    };

    let magic = read_u16(&hdr[2..4]);
    let is_bigtiff = match magic {
        42 => false,
        43 => true,
        _ => return Err(GehiError::io(format!("Unsupported TIFF magic {magic}"))),
    };

    let ifd_offset: u64 = if is_bigtiff {
        file.read_exact(&mut hdr[8..16])?;
        read_u64(&hdr[8..16])
    } else {
        u64::from(read_u32(&hdr[4..8]))
    };

    file.seek(SeekFrom::Start(ifd_offset))?;
    let entry_count: u64 = if is_bigtiff {
        let mut buf = [0u8; 8];
        file.read_exact(&mut buf)?;
        read_u64(&buf)
    } else {
        let mut buf = [0u8; 2];
        file.read_exact(&mut buf)?;
        u64::from(read_u16(&buf))
    };

    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut pixel_scale_loc: Option<(u64, u64)> = None;
    let mut tiepoint_loc: Option<(u64, u64)> = None;

    for _ in 0..entry_count.min(4096) {
        if is_bigtiff {
            let mut e = [0u8; 20];
            file.read_exact(&mut e)?;
            let tag = read_u16(&e[0..2]);
            let typ = read_u16(&e[2..4]);
            let count = read_u64(&e[4..12]);
            let val_or_off = read_u64(&e[12..20]);
            match tag {
                256 => {
                    width = Some(if typ == 3 {
                        u32::from(read_u16(&e[12..14]))
                    } else if typ == 4 {
                        read_u32(&e[12..16])
                    } else {
                        val_or_off as u32
                    });
                }
                257 => {
                    height = Some(if typ == 3 {
                        u32::from(read_u16(&e[12..14]))
                    } else if typ == 4 {
                        read_u32(&e[12..16])
                    } else {
                        val_or_off as u32
                    });
                }
                TAG_MODEL_PIXEL_SCALE if typ == 12 && count >= 2 => {
                    pixel_scale_loc = Some((val_or_off, count));
                }
                TAG_MODEL_TIEPOINT if typ == 12 && count >= 6 => {
                    tiepoint_loc = Some((val_or_off, count));
                }
                _ => {}
            }
        } else {
            let mut e = [0u8; 12];
            file.read_exact(&mut e)?;
            let tag = read_u16(&e[0..2]);
            let typ = read_u16(&e[2..4]);
            let count = u64::from(read_u32(&e[4..8]));
            let val_or_off = u64::from(read_u32(&e[8..12]));
            match tag {
                256 => {
                    width = Some(if typ == 3 {
                        u32::from(read_u16(&e[8..10]))
                    } else {
                        val_or_off as u32
                    });
                }
                257 => {
                    height = Some(if typ == 3 {
                        u32::from(read_u16(&e[8..10]))
                    } else {
                        val_or_off as u32
                    });
                }
                TAG_MODEL_PIXEL_SCALE if typ == 12 && count >= 2 => {
                    pixel_scale_loc = Some((val_or_off, count));
                }
                TAG_MODEL_TIEPOINT if typ == 12 && count >= 6 => {
                    tiepoint_loc = Some((val_or_off, count));
                }
                _ => {}
            }
        }
    }

    let width = width.ok_or_else(|| GehiError::io("TIFF missing ImageWidth tag"))?;
    let height = height.ok_or_else(|| GehiError::io("TIFF missing ImageLength tag"))?;
    let (scale_off, scale_cnt) =
        pixel_scale_loc.ok_or_else(|| GehiError::io("GeoTIFF missing ModelPixelScaleTag"))?;
    let (tie_off, tie_cnt) =
        tiepoint_loc.ok_or_else(|| GehiError::io("GeoTIFF missing ModelTiepointTag"))?;

    let mut scale_buf = vec![0u8; (scale_cnt.min(3) as usize) * 8];
    file.seek(SeekFrom::Start(scale_off))?;
    file.read_exact(&mut scale_buf)?;
    let sx = read_f64(&scale_buf[0..8]);
    let sy = read_f64(&scale_buf[8..16]);

    let mut tie_buf = vec![0u8; (tie_cnt.min(6) as usize) * 8];
    file.seek(SeekFrom::Start(tie_off))?;
    file.read_exact(&mut tie_buf)?;
    let i_px = read_f64(&tie_buf[0..8]);
    let j_px = read_f64(&tie_buf[8..16]);
    let x_geo = read_f64(&tie_buf[24..32]);
    let y_geo = read_f64(&tie_buf[32..40]);

    let origin_x = x_geo - i_px * sx;
    let origin_y = y_geo + j_px * sy;
    let geotransform = [origin_x, sx, 0.0, origin_y, 0.0, -sy];
    let bounds = bounds_from_geotransform(width, height, &geotransform);

    Ok(GeoTiffMetadata {
        width,
        height,
        geotransform,
        bounds,
    })
}
