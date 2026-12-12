mod resample;
mod tiff_reader;

pub use crate::gdal::{discover_gdal_translate, discover_gdaladdo};
pub use resample::OverviewResampling;

use crate::error::{GehiError, Result};
use crate::gdal::validate_safe_cli_path;
use crate::raster::geotiff::{BigTiffMode, Compression, DEFAULT_MAX_RASTER_BYTES};
use resample::downsample_image;
use serde::{Deserialize, Serialize};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor,
};
use tiff_reader::read_geotiff_rgba_or_rgb;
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
    let decoded = read_geotiff_rgba_or_rgb(src_tif, opts.max_raster_bytes)?;
    if decoded.bands == 4 && matches!(opts.compression, Compression::Jpeg { .. }) {
        return Err(GehiError::invalid_input(
            "JPEG-in-TIFF compression does not support 4-band RGBA alpha masks in overview/COG output; use 3-band RGB or Deflate/Zstd/Lzw",
        ));
    }
    let levels = compute_overview_levels(
        decoded.width,
        decoded.height,
        opts.block_size,
        &opts.overview_levels,
    );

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

    // Write full-resolution IFD0 with all preserved GeoTIFF tags.
    let mut main_builder = build_tiled_ifd(
        decoded.width,
        decoded.height,
        decoded.bands,
        opts.block_size,
        opts.compression,
        false,
    );
    for tag in &decoded.geo_tags {
        main_builder = main_builder.tag(tag.clone());
    }
    let main_handle = writer
        .add_image(main_builder)
        .map_err(|e| GehiError::io(format!("Failed to register full-res IFD: {e}")))?;
    write_tiled_image_blocks(
        &mut writer,
        &main_handle,
        &decoded.pixels,
        decoded.width as usize,
        decoded.height as usize,
        decoded.bands,
        opts.block_size as usize,
    )?;

    // Build and write overview IFDs using the requested resampling kernel.
    let mut cur_pixels = decoded.pixels;
    let mut cur_w = decoded.width as usize;
    let mut cur_h = decoded.height as usize;
    let mut cur_factor: u32 = 1;
    let mut written_levels = Vec::new();

    for &target_factor in &levels {
        if target_factor <= cur_factor {
            continue;
        }
        // Step by 2x when power-of-two aligned for pyramid quality, else resample directly.
        while cur_factor * 2 <= target_factor && (cur_w > 1 || cur_h > 1) {
            let next_w = (cur_w / 2).max(1);
            let next_h = (cur_h / 2).max(1);
            let next_px = downsample_image(
                &cur_pixels,
                cur_w,
                cur_h,
                next_w,
                next_h,
                decoded.bands,
                opts.resampling,
            );
            cur_pixels = next_px;
            cur_w = next_w;
            cur_h = next_h;
            cur_factor *= 2;
        }
        if cur_factor != target_factor {
            let dst_w = (decoded.width as usize / target_factor as usize).max(1);
            let dst_h = (decoded.height as usize / target_factor as usize).max(1);
            cur_pixels = downsample_image(
                &cur_pixels,
                cur_w,
                cur_h,
                dst_w,
                dst_h,
                decoded.bands,
                opts.resampling,
            );
            cur_w = dst_w;
            cur_h = dst_h;
            cur_factor = target_factor;
        }

        let ov_block = opts.block_size.min(256);
        let ov_builder = build_tiled_ifd(
            cur_w as u32,
            cur_h as u32,
            decoded.bands,
            ov_block,
            opts.compression,
            true,
        );
        let ov_handle = writer.add_image(ov_builder).map_err(|e| {
            GehiError::io(format!(
                "Failed to register overview IFD (1/{target_factor}): {e}"
            ))
        })?;
        write_tiled_image_blocks(
            &mut writer,
            &ov_handle,
            &cur_pixels,
            cur_w,
            cur_h,
            decoded.bands,
            ov_block as usize,
        )?;
        written_levels.push(target_factor);
    }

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

fn write_tiled_image_blocks<W: std::io::Write + std::io::Seek>(
    writer: &mut TiffWriter<W>,
    handle: &tiff_writer::ImageHandle,
    pixels: &[u8],
    width: usize,
    height: usize,
    bands: usize,
    tile_sz: usize,
) -> Result<()> {
    let tiles_x = width.div_ceil(tile_sz);
    let tiles_y = height.div_ceil(tile_sz);
    let mut tile_buf = vec![0u8; tile_sz * tile_sz * bands];

    for ty in 0..tiles_y {
        let y0 = ty * tile_sz;
        let copy_h = (height - y0).min(tile_sz);
        for tx in 0..tiles_x {
            let x0 = tx * tile_sz;
            let copy_w = (width - x0).min(tile_sz);
            if copy_w < tile_sz || copy_h < tile_sz {
                tile_buf.fill(0);
            }
            let row_bytes = copy_w * bands;
            for ly in 0..copy_h {
                let src_off = ((y0 + ly) * width + x0) * bands;
                let dst_off = ly * tile_sz * bands;
                tile_buf[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&pixels[src_off..src_off + row_bytes]);
            }
            let block_idx = ty * tiles_x + tx;
            writer
                .write_block(handle, block_idx, &tile_buf)
                .map_err(|e| {
                    GehiError::io(format!(
                        "Failed to write overview TIFF block {block_idx}: {e}"
                    ))
                })?;
        }
    }
    Ok(())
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

fn ensure_parent_dir(path: &Path) -> Result<PathBuf> {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)?;
            Ok(p.to_path_buf())
        }
        _ => Ok(PathBuf::from(".")),
    }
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
