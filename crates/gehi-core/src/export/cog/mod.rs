mod plane;
mod resample;

pub use crate::gdal::{discover_gdal_translate, discover_gdaladdo};
pub use resample::OverviewResampling;

use crate::error::{GehiError, Result};
use crate::fs_util::ensure_parent_dir;
use crate::gdal::validate_safe_cli_path;
use crate::raster::geotiff::{BigTiffMode, Compression, DEFAULT_MAX_RASTER_BYTES};
use crate::raster::tiff_ifd::TiffIfdReader;
use plane::{RasterPlane, RasterPlaneSink};
use resample::{downsample_rows_window, needed_src_row_range};
use serde::{Deserialize, Serialize};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor,
};
use tiff_writer::{ImageBuilder, JpegOptions, TiffVariant, TiffWriter, WriteOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CogBackend {
    /// Produced via external `gdal_translate -of COG`.
    GdalCog,
    /// Produced via pure-Rust `tiff-writer` tiled multi-IFD overview pyramid.
    PureRustTiledOverviews,
}

/// Configuration for [`build_cog_or_overviews`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CogOptions {
    pub compression: Compression,
    /// Explicit overview decimation factors (e.g. `[2, 4, 8]`). If empty, auto-computed as powers
    /// of 2 (`2, 4, 8, ...`) down to tile/block size.
    pub overview_levels: Vec<u32>,
    pub resampling: OverviewResampling,
    /// Tile block size in pixels (must be a multiple of 16, default `256`).
    pub block_size: u32,
    pub bigtiff: BigTiffMode,
    pub overwrite: bool,
    pub gdal_translate_bin: Option<PathBuf>,
    /// Forces the pure-Rust tiled overview fallback even when `gdal_translate` is installed.
    pub force_pure_rust: bool,
    /// Maximum uncompressed full-resolution raster buffer allowed in the pure-Rust overview
    /// fallback (default `512 MiB`; `None` or `Some(0)` disables the cap).
    pub max_raster_bytes: Option<u64>,
}

impl Default for CogOptions {
    fn default() -> Self {
        Self {
            compression: Compression::Deflate,
            overview_levels: Vec::new(),
            resampling: OverviewResampling::Average,
            block_size: 256,
            bigtiff: BigTiffMode::Auto,
            overwrite: false,
            gdal_translate_bin: None,
            force_pure_rust: false,
            max_raster_bytes: Some(DEFAULT_MAX_RASTER_BYTES),
        }
    }
}

/// Summary returned by [`build_cog_or_overviews`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CogReport {
    pub path: PathBuf,
    pub backend: CogBackend,
    pub overview_levels: Vec<u32>,
    pub bytes_written: u64,
}

/// Builds a Cloud Optimized GeoTIFF (COG) via `gdal_translate -of COG` when available, or falls
/// back to a pure-Rust tiled multi-level overview GeoTIFF (2×2 box-filter downsampled overview
/// IFDs via `tiff-writer`) when GDAL binaries are absent or `opts.force_pure_rust` is set.
pub fn build_cog_or_overviews(
    src_tif: &Path,
    dst_tif: &Path,
    opts: &CogOptions,
) -> Result<CogReport> {
    validate_safe_cli_path(src_tif, "src_tif")?;
    validate_safe_cli_path(dst_tif, "dst_tif")?;

    if !src_tif.is_file() {
        return Err(GehiError::io(format!(
            "Source GeoTIFF does not exist: '{}'",
            src_tif.display()
        )));
    }
    if !opts.overwrite && dst_tif.exists() {
        return Err(GehiError::io(format!(
            "Output COG/overview GeoTIFF already exists: '{}' (pass overwrite=true to replace)",
            dst_tif.display()
        )));
    }
    if opts.block_size == 0 || !opts.block_size.is_multiple_of(16) || opts.block_size > 4096 {
        return Err(GehiError::invalid_input(format!(
            "Invalid COG block_size {}: must be a multiple of 16 in [16, 4096]",
            opts.block_size
        )));
    }

    if !opts.force_pure_rust
        && let Some(bin) = discover_gdal_translate(opts.gdal_translate_bin.as_deref())
    {
        return build_cog_with_gdal(&bin, src_tif, dst_tif, opts);
    }

    build_overviews_pure_rust(src_tif, dst_tif, opts)
}

fn build_cog_with_gdal(
    gdal_translate: &Path,
    src_tif: &Path,
    dst_tif: &Path,
    opts: &CogOptions,
) -> Result<CogReport> {
    let parent_dir = ensure_parent_dir(dst_tif)?;
    let tmp_file = NamedTempFile::new_in(&parent_dir)?;
    let tmp_path = tmp_file.into_temp_path();
    let tmp_path_buf = tmp_path.to_path_buf();

    let mut cmd = Command::new(gdal_translate);
    cmd.arg("-of")
        .arg("COG")
        .arg("-co")
        .arg(format!("BLOCKSIZE={}", opts.block_size))
        .arg("-co")
        .arg(format!(
            "OVERVIEW_RESAMPLING={}",
            opts.resampling.as_gdal_str()
        ));

    match opts.compression {
        Compression::Deflate => {
            cmd.arg("-co").arg("COMPRESS=DEFLATE");
            cmd.arg("-co").arg("PREDICTOR=2");
        }
        Compression::Zstd => {
            cmd.arg("-co").arg("COMPRESS=ZSTD");
            cmd.arg("-co").arg("PREDICTOR=2");
        }
        Compression::Lzw => {
            cmd.arg("-co").arg("COMPRESS=LZW");
            cmd.arg("-co").arg("PREDICTOR=2");
        }
        Compression::Jpeg { quality } => {
            cmd.arg("-co").arg("COMPRESS=JPEG");
            cmd.arg("-co").arg(format!("QUALITY={quality}"));
        }
        Compression::None => {
            cmd.arg("-co").arg("COMPRESS=NONE");
        }
    }

    match opts.bigtiff {
        BigTiffMode::Auto => {
            cmd.arg("-co").arg("BIGTIFF=IF_SAFER");
        }
        BigTiffMode::ForceBigTiff => {
            cmd.arg("-co").arg("BIGTIFF=YES");
        }
        BigTiffMode::Classic => {
            cmd.arg("-co").arg("BIGTIFF=NO");
        }
    }

    cmd.arg(src_tif).arg(&tmp_path_buf);

    let output = cmd.output().map_err(|e| {
        GehiError::io(format!(
            "Failed to spawn gdal_translate '{}': {e}",
            gdal_translate.display()
        ))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GehiError::io(format!(
            "gdal_translate -of COG exited with status {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    persist_atomic_temp_path(tmp_path, dst_tif, opts.overwrite)?;
    let bytes_written = std::fs::metadata(dst_tif).map(|m| m.len()).unwrap_or(0);

    Ok(CogReport {
        path: dst_tif.to_path_buf(),
        backend: CogBackend::GdalCog,
        overview_levels: opts.overview_levels.clone(),
        bytes_written,
    })
}

fn build_overviews_pure_rust(
    src_tif: &Path,
    dst_tif: &Path,
    opts: &CogOptions,
) -> Result<CogReport> {
    let mut reader = TiffIfdReader::open(src_tif)?;
    let width = reader.width;
    let height = reader.height;
    let bands = reader.bands;
    if bands != 3 && bands != 4 {
        return Err(GehiError::invalid_input(format!(
            "Pure-Rust overview fallback supports 3-band RGB or 4-band RGBA 8-bit GeoTIFFs, got {bands} bands"
        )));
    }
    if bands == 4 && matches!(opts.compression, Compression::Jpeg { .. }) {
        return Err(GehiError::invalid_input(
            "JPEG-in-TIFF compression does not support 4-band RGBA alpha masks in overview/COG output; use 3-band RGB or Deflate/Zstd/Lzw",
        ));
    }

    let block_sz = opts.block_size as usize;
    let stripe_h = block_sz.min((height as usize).max(1));
    let stripe_bytes = (width as usize)
        .checked_mul(stripe_h)
        .and_then(|v| v.checked_mul(bands))
        .ok_or_else(|| GehiError::budget_exceeded("GeoTIFF stripe buffer size overflow"))?;
    if let Some(limit) = opts.max_raster_bytes
        && limit > 0
        && (stripe_bytes as u64) > limit
    {
        return Err(GehiError::budget_exceeded(format!(
            "Pure-Rust streaming overview fallback requires {stripe_bytes} stripe bytes ({width}x{stripe_h}x{bands}), exceeding max_raster_bytes ({limit})"
        ))
        .with_hint(
            "Install GDAL (`gdal_translate`), reduce block_size/AOI/zoom, or raise max_raster_bytes.",
        ));
    }

    let levels = compute_overview_levels(width, height, opts.block_size, &opts.overview_levels);
    let geo_tags = reader.geo_tags();

    let parent_dir = ensure_parent_dir(dst_tif)?;
    let tmp = NamedTempFile::new_in(&parent_dir)?;

    let variant = match opts.bigtiff {
        BigTiffMode::Auto => TiffVariant::Auto,
        BigTiffMode::ForceBigTiff => TiffVariant::BigTiff,
        BigTiffMode::Classic => TiffVariant::Classic,
    };

    let mut writer = TiffWriter::new(
        BufWriter::new(tmp),
        WriteOptions {
            byte_order: ByteOrder::LittleEndian,
            variant,
        },
    )
    .map_err(|e| GehiError::io(format!("Failed to initialize overview TIFF writer: {e}")))?;

    // Stream full-resolution IFD0 stripe-by-stripe with all preserved GeoTIFF tags.
    let mut main_builder = build_tiled_ifd(
        width,
        height,
        bands,
        opts.block_size,
        opts.compression,
        false,
    );
    for tag in &geo_tags {
        main_builder = main_builder.tag(tag.clone());
    }
    let main_handle = writer
        .add_image(main_builder)
        .map_err(|e| GehiError::io(format!("Failed to register full-res IFD: {e}")))?;
    write_ifd0_streaming(
        &mut reader,
        &mut writer,
        &main_handle,
        width as usize,
        height as usize,
        bands,
        block_sz,
    )?;

    // Build and write overview IFDs stripe-by-stripe using the requested resampling kernel.
    // Intermediate levels fit in RAM when <= max_raster_bytes, or spill cleanly to temp files.
    let mut cur_plane = RasterPlane::Tiff(Box::new(reader));
    let mut cur_factor: u32 = 1;
    let mut written_levels = Vec::new();
    let ov_block = opts.block_size.min(256) as usize;

    for (lvl_idx, &target_factor) in levels.iter().enumerate() {
        if target_factor <= cur_factor {
            continue;
        }
        let has_more_levels = lvl_idx + 1 < levels.len();

        // Step by 2x when power-of-two aligned for pyramid quality, else resample directly.
        while cur_factor * 2 <= target_factor && (cur_plane.width() > 1 || cur_plane.height() > 1) {
            let next_w = (cur_plane.width() / 2).max(1);
            let next_h = (cur_plane.height() / 2).max(1);
            let is_target_ifd = cur_factor * 2 == target_factor;
            let keep_plane = !is_target_ifd || has_more_levels;

            let ov_handle = if is_target_ifd {
                let ov_builder = build_tiled_ifd(
                    next_w as u32,
                    next_h as u32,
                    bands,
                    ov_block as u32,
                    opts.compression,
                    true,
                );
                Some(writer.add_image(ov_builder).map_err(|e| {
                    GehiError::io(format!(
                        "Failed to register overview IFD (1/{target_factor}): {e}"
                    ))
                })?)
            } else {
                None
            };

            let maybe_next = stream_downsample_level(
                &mut cur_plane,
                next_w,
                next_h,
                opts.resampling,
                ov_block,
                opts.max_raster_bytes,
                &parent_dir,
                keep_plane,
                ov_handle.as_ref().map(|h| (&mut writer, h)),
            )?;
            if let Some(next_plane) = maybe_next {
                cur_plane = next_plane;
            }
            cur_factor *= 2;
        }

        if cur_factor != target_factor {
            let dst_w = (width as usize / target_factor as usize).max(1);
            let dst_h = (height as usize / target_factor as usize).max(1);
            let ov_builder = build_tiled_ifd(
                dst_w as u32,
                dst_h as u32,
                bands,
                ov_block as u32,
                opts.compression,
                true,
            );
            let ov_handle = writer.add_image(ov_builder).map_err(|e| {
                GehiError::io(format!(
                    "Failed to register overview IFD (1/{target_factor}): {e}"
                ))
            })?;
            let maybe_next = stream_downsample_level(
                &mut cur_plane,
                dst_w,
                dst_h,
                opts.resampling,
                ov_block,
                opts.max_raster_bytes,
                &parent_dir,
                has_more_levels,
                Some((&mut writer, &ov_handle)),
            )?;
            if let Some(next_plane) = maybe_next {
                cur_plane = next_plane;
            }
            cur_factor = target_factor;
        }

        written_levels.push(target_factor);
    }

    // Release source/spill file handles before finalizing/persisting (important on Windows when
    // src_tif == dst_tif for in-place COG conversion).
    drop(cur_plane);

    let buf_writer = writer
        .finish()
        .map_err(|e| GehiError::io(format!("Failed to finalize overview GeoTIFF: {e}")))?;
    let temp_file = buf_writer
        .into_inner()
        .map_err(|e| GehiError::io(format!("Failed to flush overview GeoTIFF: {}", e.error())))?;
    temp_file
        .as_file()
        .sync_all()
        .map_err(|e| GehiError::io(format!("Failed to sync overview GeoTIFF: {e}")))?;

    let bytes_written = temp_file.as_file().metadata().map(|m| m.len()).unwrap_or(0);

    persist_atomic_temp_file(temp_file, dst_tif, opts.overwrite)?;

    Ok(CogReport {
        path: dst_tif.to_path_buf(),
        backend: CogBackend::PureRustTiledOverviews,
        overview_levels: written_levels,
        bytes_written,
    })
}

fn write_ifd0_streaming<W: std::io::Write + std::io::Seek>(
    reader: &mut TiffIfdReader,
    writer: &mut TiffWriter<W>,
    handle: &tiff_writer::ImageHandle,
    width: usize,
    height: usize,
    bands: usize,
    tile_sz: usize,
) -> Result<()> {
    let tiles_x = width.div_ceil(tile_sz);
    let tiles_y = height.div_ceil(tile_sz);
    let mut stripe_buf = vec![0u8; tile_sz.min(height.max(1)) * width * bands];
    let mut tile_buf = vec![0u8; tile_sz * tile_sz * bands];

    for ty in 0..tiles_y {
        let y0 = ty * tile_sz;
        let copy_h = (height - y0).min(tile_sz);
        reader.read_stripe(y0, copy_h, &mut stripe_buf)?;
        write_stripe_tiles(
            writer,
            handle,
            &stripe_buf,
            width,
            copy_h,
            bands,
            tile_sz,
            ty,
            tiles_x,
            &mut tile_buf,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_downsample_level<W: std::io::Write + std::io::Seek>(
    src: &mut RasterPlane,
    dst_w: usize,
    dst_h: usize,
    resampling: OverviewResampling,
    tile_sz: usize,
    ram_budget: Option<u64>,
    spill_dir: &Path,
    keep_plane: bool,
    mut ifd_out: Option<(&mut TiffWriter<W>, &tiff_writer::ImageHandle)>,
) -> Result<Option<RasterPlane>> {
    let src_w = src.width();
    let src_h = src.height();
    let bands = src.bands();
    let tiles_x = dst_w.div_ceil(tile_sz);
    let tiles_y = dst_h.div_ceil(tile_sz);

    let mut sink = if keep_plane {
        Some(RasterPlaneSink::create(
            dst_w, dst_h, bands, ram_budget, spill_dir,
        )?)
    } else {
        None
    };

    let mut dst_stripe = vec![0u8; tile_sz.min(dst_h.max(1)) * dst_w * bands];
    let mut tile_buf = if ifd_out.is_some() {
        vec![0u8; tile_sz * tile_sz * bands]
    } else {
        Vec::new()
    };
    let mut src_window = Vec::new();
    // Sub-batch destination rows so the needed source window stays bounded in memory.
    let sub_batch_rows = (tile_sz / 2).clamp(1, 64);

    for ty in 0..tiles_y {
        let dst_y0 = ty * tile_sz;
        let stripe_h = (dst_h - dst_y0).min(tile_sz);
        let stripe_bytes = stripe_h * dst_w * bands;

        let mut local_y = 0usize;
        while local_y < stripe_h {
            let chunk_h = (stripe_h - local_y).min(sub_batch_rows);
            let cur_dst_y = dst_y0 + local_y;
            let (src_y0, src_y1) =
                needed_src_row_range(resampling, src_w, src_h, dst_w, dst_h, cur_dst_y, chunk_h);
            let src_rows = src_y1.saturating_sub(src_y0);
            let needed_bytes = src_rows * src_w * bands;
            if src_window.len() < needed_bytes {
                src_window.resize(needed_bytes, 0);
            }
            src.read_rows(src_y0, src_rows, &mut src_window[..needed_bytes])?;

            let dst_off = local_y * dst_w * bands;
            let dst_len = chunk_h * dst_w * bands;
            downsample_rows_window(
                &src_window[..needed_bytes],
                src_y0,
                src_w,
                src_h,
                &mut dst_stripe[dst_off..dst_off + dst_len],
                cur_dst_y,
                chunk_h,
                dst_w,
                dst_h,
                bands,
                resampling,
            );
            local_y += chunk_h;
        }

        if let Some((ref mut writer, handle)) = ifd_out {
            write_stripe_tiles(
                writer,
                handle,
                &dst_stripe[..stripe_bytes],
                dst_w,
                stripe_h,
                bands,
                tile_sz,
                ty,
                tiles_x,
                &mut tile_buf,
            )?;
        }
        if let Some(ref mut s) = sink {
            s.append_rows(&dst_stripe[..stripe_bytes])?;
        }
    }

    match sink {
        Some(s) => Ok(Some(s.finish()?)),
        None => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_stripe_tiles<W: std::io::Write + std::io::Seek>(
    writer: &mut TiffWriter<W>,
    handle: &tiff_writer::ImageHandle,
    stripe_pixels: &[u8],
    width: usize,
    stripe_h: usize,
    bands: usize,
    tile_sz: usize,
    ty: usize,
    tiles_x: usize,
    tile_buf: &mut [u8],
) -> Result<()> {
    for tx in 0..tiles_x {
        let x0 = tx * tile_sz;
        let copy_w = (width - x0).min(tile_sz);
        if copy_w < tile_sz || stripe_h < tile_sz {
            tile_buf.fill(0);
        }
        let row_bytes = copy_w * bands;
        for ly in 0..stripe_h {
            let src_off = (ly * width + x0) * bands;
            let dst_off = ly * tile_sz * bands;
            tile_buf[dst_off..dst_off + row_bytes]
                .copy_from_slice(&stripe_pixels[src_off..src_off + row_bytes]);
        }
        let block_idx = ty * tiles_x + tx;
        writer
            .write_block(handle, block_idx, tile_buf)
            .map_err(|e| {
                GehiError::io(format!(
                    "Failed to write overview TIFF block {block_idx}: {e}"
                ))
            })?;
    }
    Ok(())
}

fn build_tiled_ifd(
    width: u32,
    height: u32,
    bands: usize,
    block_size: u32,
    compression: Compression,
    is_overview: bool,
) -> ImageBuilder {
    let (tiff_comp, predictor, jpeg_opts, deflate_level) = match compression {
        Compression::Deflate => (
            tiff_core::Compression::Deflate,
            Predictor::Horizontal,
            None,
            Some(2u32),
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
        Compression::Jpeg { quality } => (
            tiff_core::Compression::Jpeg,
            Predictor::None,
            Some(JpegOptions { quality }),
            None,
        ),
        Compression::None => (tiff_core::Compression::None, Predictor::None, None, None),
    };

    let photometric = if matches!(compression, Compression::Jpeg { .. }) {
        PhotometricInterpretation::YCbCr
    } else {
        PhotometricInterpretation::Rgb
    };

    let mut builder = ImageBuilder::new(width, height)
        .sample_type::<u8>()
        .samples_per_pixel(bands as u16)
        .photometric(photometric)
        .planar_configuration(PlanarConfiguration::Chunky)
        .compression(tiff_comp)
        .predictor(predictor)
        .tiles(block_size, block_size);

    if let Some(level) = deflate_level {
        builder = builder.deflate_level(level);
    }
    if let Some(j) = jpeg_opts {
        builder = builder.jpeg_options(j);
    }
    if bands == 4 {
        builder = builder.extra_samples(vec![ExtraSample::UnassociatedAlpha]);
    }
    if is_overview {
        builder = builder.overview();
    }
    builder
}

fn compute_overview_levels(
    width: u32,
    height: u32,
    block_size: u32,
    requested: &[u32],
) -> Vec<u32> {
    if !requested.is_empty() {
        let mut lvls: Vec<u32> = requested.iter().copied().filter(|&f| f >= 2).collect();
        lvls.sort_unstable();
        lvls.dedup();
        return lvls;
    }

    let mut levels = Vec::new();
    let max_dim = width.max(height);
    let mut factor = 2u32;
    while max_dim / factor >= block_size.min(128) && factor <= 1024 {
        levels.push(factor);
        factor *= 2;
    }
    if levels.is_empty() && max_dim > 1 {
        levels.push(2);
    }
    levels
}

fn persist_atomic_temp_file(tmp: NamedTempFile, dst: &Path, overwrite: bool) -> Result<()> {
    let res = if overwrite {
        tmp.persist(dst)
    } else {
        tmp.persist_noclobber(dst)
    };
    res.map(|_| ()).map_err(|e| {
        GehiError::io(format!(
            "Failed to atomically persist '{}': {}",
            dst.display(),
            e.error
        ))
    })
}

fn persist_atomic_temp_path(tmp: tempfile::TempPath, dst: &Path, overwrite: bool) -> Result<()> {
    let res = if overwrite {
        tmp.persist(dst)
    } else {
        tmp.persist_noclobber(dst)
    };
    res.map_err(|e| {
        GehiError::io(format!(
            "Failed to atomically persist '{}': {}",
            dst.display(),
            e.error
        ))
    })
}

// ============================================================================
