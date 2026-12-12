use super::sidecar::write_world_file_with_overwrite;
use super::{
    BigTiffMode, Compression, DEFAULT_DEFLATE_LEVEL, DEFAULT_MAX_RASTER_BYTES,
    EPSG_4326_GEO_KEY_DIRECTORY, GeoTiffWriteReport, GeoTiffWriterOptions, JpegPassthroughOptions,
    RasterGridSpec, TAG_GEO_KEY_DIRECTORY, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT,
};
use crate::error::{GehiError, Result};
use crate::raster::decode::{
    RgbTile, TILE_SIZE, inspect_jpeg_header, validate_and_decode_jpeg, validate_jpeg_bytes,
};
use crate::tile::{Aoi, KeyholeTile};
use flate2::{Compress, FlushCompress, Status};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor, Tag,
    TagValue,
};
use tiff_writer::compress::{BlockEncodingOptions, compress_block};
use tiff_writer::{ImageBuilder, ImageHandle, JpegOptions, TiffVariant, TiffWriter, WriteOptions};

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

pub(super) fn persist_named_temp(
    tmp: NamedTempFile,
    dest: &Path,
    overwrite: bool,
    label: &str,
) -> Result<()> {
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
