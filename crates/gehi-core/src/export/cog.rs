use crate::error::{GehiError, Result};
use crate::raster::geotiff::{
    BigTiffMode, Compression, TAG_GEO_KEY_DIRECTORY, TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT,
};
use crate::vector::reproject::validate_safe_cli_path;
use flate2::read::ZlibDecoder;
use serde::{Deserialize, Serialize};
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;
use tiff_core::{
    ByteOrder, ExtraSample, PhotometricInterpretation, PlanarConfiguration, Predictor, Tag,
    TagValue,
};
use tiff_writer::{ImageBuilder, JpegOptions, TiffVariant, TiffWriter, WriteOptions};

const TAG_GEO_DOUBLE_PARAMS: u16 = 34736;
const TAG_GEO_ASCII_PARAMS: u16 = 34737;

/// Overview resampling algorithm used by GDAL COG generation or pure-Rust downsampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverviewResampling {
    #[default]
    Average,
    Nearest,
    Bilinear,
    Cubic,
}

impl OverviewResampling {
    const fn as_gdal_str(self) -> &'static str {
        match self {
            Self::Average => "AVERAGE",
            Self::Nearest => "NEAREST",
            Self::Bilinear => "BILINEAR",
            Self::Cubic => "CUBIC",
        }
    }
}

/// Backend used to produce the COG / tiled overview GeoTIFF.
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

/// Discovers an external `gdal_translate` binary from `explicit_bin`, `GDAL_TRANSLATE_BIN`,
/// `PATH`, or `CONDA_PREFIX`.
pub fn discover_gdal_translate(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    discover_gdal_tool("GDAL_TRANSLATE_BIN", "gdal_translate", explicit_bin)
}

/// Discovers an external `gdaladdo` binary from `explicit_bin`, `GDALADDO_BIN`, `PATH`, or `CONDA_PREFIX`.
pub fn discover_gdaladdo(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    discover_gdal_tool("GDALADDO_BIN", "gdaladdo", explicit_bin)
}

fn discover_gdal_tool(
    env_var: &str,
    base_name: &str,
    explicit_bin: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = explicit_bin {
        return p.is_file().then(|| p.to_path_buf());
    }

    if let Some(env_bin) = std::env::var_os(env_var)
        && !env_bin.is_empty()
    {
        let candidate = PathBuf::from(env_bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let exe_name = if cfg!(windows) {
        format!("{base_name}.exe")
    } else {
        base_name.to_string()
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(conda_prefix) = std::env::var_os("CONDA_PREFIX") {
        let base = PathBuf::from(conda_prefix);
        for rel in [
            Path::new("Library").join("bin").join(&exe_name),
            Path::new("bin").join(&exe_name),
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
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
    let decoded = read_geotiff_rgba_or_rgb(src_tif)?;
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

    // Build and write overview IFDs via iterative 2x2 box-filter downsampling.
    let mut cur_pixels = decoded.pixels;
    let mut cur_w = decoded.width as usize;
    let mut cur_h = decoded.height as usize;
    let mut cur_factor: u32 = 1;
    let mut written_levels = Vec::new();

    for &target_factor in &levels {
        if target_factor <= cur_factor {
            continue;
        }
        // Step by 2x box filter when power-of-two aligned, else direct box downsample to target dims.
        while cur_factor * 2 <= target_factor && (cur_w > 1 || cur_h > 1) {
            let (next_w, next_h, next_px) =
                downsample_box_2x(&cur_pixels, cur_w, cur_h, decoded.bands);
            cur_pixels = next_px;
            cur_w = next_w;
            cur_h = next_h;
            cur_factor *= 2;
        }
        if cur_factor != target_factor {
            let dst_w = (decoded.width as usize / target_factor as usize).max(1);
            let dst_h = (decoded.height as usize / target_factor as usize).max(1);
            cur_pixels =
                downsample_box_arbitrary(&cur_pixels, cur_w, cur_h, dst_w, dst_h, decoded.bands);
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

    let mut builder = ImageBuilder::new(width, height)
        .sample_type::<u8>()
        .samples_per_pixel(bands as u16)
        .photometric(PhotometricInterpretation::Rgb)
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

fn downsample_box_2x(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    bands: usize,
) -> (usize, usize, Vec<u8>) {
    let dst_w = (src_w / 2).max(1);
    let dst_h = (src_h / 2).max(1);
    let mut dst = vec![0u8; dst_w * dst_h * bands];

    for dy in 0..dst_h {
        let sy0 = (dy * 2).min(src_h - 1);
        let sy1 = (sy0 + 1).min(src_h - 1);
        for dx in 0..dst_w {
            let sx0 = (dx * 2).min(src_w - 1);
            let sx1 = (sx0 + 1).min(src_w - 1);
            let i00 = (sy0 * src_w + sx0) * bands;
            let i10 = (sy0 * src_w + sx1) * bands;
            let i01 = (sy1 * src_w + sx0) * bands;
            let i11 = (sy1 * src_w + sx1) * bands;
            let out_idx = (dy * dst_w + dx) * bands;
            for c in 0..bands {
                let sum = u32::from(src[i00 + c])
                    + u32::from(src[i10 + c])
                    + u32::from(src[i01 + c])
                    + u32::from(src[i11 + c]);
                dst[out_idx + c] = ((sum + 2) / 4) as u8;
            }
        }
    }
    (dst_w, dst_h, dst)
}

fn downsample_box_arbitrary(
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

    for dy in 0..dst_h {
        let y0 = ((dy as f64) * scale_y).floor() as usize;
        let y1 = (((dy + 1) as f64) * scale_y).ceil() as usize;
        let y1 = y1.clamp(y0 + 1, src_h);
        for dx in 0..dst_w {
            let x0 = ((dx as f64) * scale_x).floor() as usize;
            let x1 = (((dx + 1) as f64) * scale_x).ceil() as usize;
            let x1 = x1.clamp(x0 + 1, src_w);
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            let mut sums = [0u32; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let idx = (sy * src_w + sx) * bands;
                    for c in 0..bands {
                        sums[c] += u32::from(src[idx + c]);
                    }
                }
            }
            let out_idx = (dy * dst_w + dx) * bands;
            for c in 0..bands {
                dst[out_idx + c] = ((sums[c] + count / 2) / count) as u8;
            }
        }
    }
    dst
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
// Minimal pure-Rust GeoTIFF reader (Classic + BigTIFF, tiled/stripped,
// Uncompressed + Deflate + HorizontalDifferencing) for the pure-Rust overview
// fallback when GDAL binaries are unavailable.
// ============================================================================

struct DecodedGeoTiff {
    width: u32,
    height: u32,
    bands: usize,
    pixels: Vec<u8>,
    geo_tags: Vec<Tag>,
}

fn read_geotiff_rgba_or_rgb(path: &Path) -> Result<DecodedGeoTiff> {
    let data = std::fs::read(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read source GeoTIFF '{}': {e}",
            path.display()
        ))
    })?;
    if data.len() < 8 {
        return Err(GehiError::invalid_input("Source TIFF is too short"));
    }

    let le = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err(GehiError::invalid_input("Invalid TIFF byte order header")),
    };
    let version = read_u16(&data, 2, le)?;
    let (is_big, ifd0_offset) = match version {
        42 => (false, u64::from(read_u32(&data, 4, le)?)),
        43 => {
            if data.len() < 16 {
                return Err(GehiError::invalid_input("Truncated BigTIFF header"));
            }
            (true, read_u64(&data, 8, le)?)
        }
        other => {
            return Err(GehiError::invalid_input(format!(
                "Unsupported TIFF version: {other}"
            )));
        }
    };

    let entries = parse_ifd(&data, ifd0_offset, le, is_big)?;

    let width = get_u64_tag(&entries, 256, &data, le)?
        .ok_or_else(|| GehiError::invalid_input("TIFF missing ImageWidth (256)"))?
        as u32;
    let height = get_u64_tag(&entries, 257, &data, le)?
        .ok_or_else(|| GehiError::invalid_input("TIFF missing ImageLength (257)"))?
        as u32;
    let compression = get_u64_tag(&entries, 259, &data, le)?.unwrap_or(1) as u16;
    let bands = get_u64_tag(&entries, 277, &data, le)?.unwrap_or(3) as usize;
    let predictor = get_u64_tag(&entries, 317, &data, le)?.unwrap_or(1) as u16;

    if bands != 3 && bands != 4 {
        return Err(GehiError::invalid_input(format!(
            "Pure-Rust overview fallback supports 3-band RGB or 4-band RGBA 8-bit GeoTIFFs, got {bands} bands"
        )));
    }

    let total_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(bands))
        .ok_or_else(|| GehiError::budget_exceeded("GeoTIFF pixel buffer size overflow"))?;
    let mut pixels = vec![0u8; total_bytes];

    let tile_w = get_u64_tag(&entries, 322, &data, le)?.map(|v| v as usize);
    let tile_h = get_u64_tag(&entries, 323, &data, le)?.map(|v| v as usize);

    if let (Some(tw), Some(th)) = (tile_w, tile_h) {
        let offsets = get_u64_array_tag(&entries, 324, &data, le)?;
        let counts = get_u64_array_tag(&entries, 325, &data, le)?;
        if offsets.len() != counts.len() {
            return Err(GehiError::invalid_input(
                "TIFF TileOffsets / TileByteCounts length mismatch",
            ));
        }
        let tiles_x = (width as usize).div_ceil(tw);
        let tiles_y = (height as usize).div_ceil(th);
        for ty in 0..tiles_y {
            let y0 = ty * th;
            let copy_h = (height as usize - y0).min(th);
            for tx in 0..tiles_x {
                let block_idx = ty * tiles_x + tx;
                if block_idx >= offsets.len() {
                    break;
                }
                let off = offsets[block_idx] as usize;
                let cnt = counts[block_idx] as usize;
                if cnt == 0 {
                    continue;
                }
                if off.saturating_add(cnt) > data.len() {
                    return Err(GehiError::invalid_input("TIFF tile offset out of bounds"));
                }
                let expected = tw * th * bands;
                let mut block =
                    decompress_tiff_block(&data[off..off + cnt], compression, expected)?;
                if predictor == 2 {
                    undo_horizontal_differencing(&mut block, tw, th, bands);
                }
                let x0 = tx * tw;
                let copy_w = (width as usize - x0).min(tw);
                let row_bytes = copy_w * bands;
                for ly in 0..copy_h {
                    let src_off = ly * tw * bands;
                    let dst_off = ((y0 + ly) * (width as usize) + x0) * bands;
                    if src_off + row_bytes <= block.len() {
                        pixels[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&block[src_off..src_off + row_bytes]);
                    }
                }
            }
        }
    } else {
        let offsets = get_u64_array_tag(&entries, 273, &data, le)?;
        let counts = get_u64_array_tag(&entries, 279, &data, le)?;
        let rows_per_strip = get_u64_tag(&entries, 278, &data, le)?
            .map(|v| v as usize)
            .unwrap_or(height as usize);
        for (strip_idx, (&off_u64, &cnt_u64)) in offsets.iter().zip(counts.iter()).enumerate() {
            let y0 = strip_idx * rows_per_strip;
            if y0 >= height as usize {
                break;
            }
            let strip_h = (height as usize - y0).min(rows_per_strip);
            let off = off_u64 as usize;
            let cnt = cnt_u64 as usize;
            if cnt == 0 {
                continue;
            }
            if off.saturating_add(cnt) > data.len() {
                return Err(GehiError::invalid_input("TIFF strip offset out of bounds"));
            }
            let expected = (width as usize) * strip_h * bands;
            let mut strip = decompress_tiff_block(&data[off..off + cnt], compression, expected)?;
            if predictor == 2 {
                undo_horizontal_differencing(&mut strip, width as usize, strip_h, bands);
            }
            let copy_len = expected.min(strip.len());
            let dst_off = y0 * (width as usize) * bands;
            pixels[dst_off..dst_off + copy_len].copy_from_slice(&strip[..copy_len]);
        }
    }

    // Preserve GeoTIFF tags if present.
    let mut geo_tags = Vec::new();
    if let Some(vals) = get_f64_array_tag(&entries, TAG_MODEL_PIXEL_SCALE, &data, le)? {
        geo_tags.push(Tag::new(TAG_MODEL_PIXEL_SCALE, TagValue::Double(vals)));
    }
    if let Some(vals) = get_f64_array_tag(&entries, TAG_MODEL_TIEPOINT, &data, le)? {
        geo_tags.push(Tag::new(TAG_MODEL_TIEPOINT, TagValue::Double(vals)));
    }
    if let Some(vals) = get_u16_array_tag(&entries, TAG_GEO_KEY_DIRECTORY, &data, le)? {
        geo_tags.push(Tag::new(TAG_GEO_KEY_DIRECTORY, TagValue::Short(vals)));
    }
    if let Some(vals) = get_f64_array_tag(&entries, TAG_GEO_DOUBLE_PARAMS, &data, le)? {
        geo_tags.push(Tag::new(TAG_GEO_DOUBLE_PARAMS, TagValue::Double(vals)));
    }
    if let Some(s) = get_ascii_tag(&entries, TAG_GEO_ASCII_PARAMS, &data)? {
        geo_tags.push(Tag::new(TAG_GEO_ASCII_PARAMS, TagValue::Ascii(s)));
    }

    Ok(DecodedGeoTiff {
        width,
        height,
        bands,
        pixels,
        geo_tags,
    })
}

fn decompress_tiff_block(raw: &[u8], compression: u16, expected_len: usize) -> Result<Vec<u8>> {
    match compression {
        1 => Ok(raw.to_vec()),
        8 | 32946 => {
            let mut decoder = ZlibDecoder::new(raw);
            let mut out = Vec::with_capacity(expected_len);
            decoder.read_to_end(&mut out).map_err(|e| {
                GehiError::invalid_input(format!("Failed to deflate-decompress TIFF block: {e}"))
            })?;
            Ok(out)
        }
        other => Err(GehiError::invalid_input(format!(
            "Pure-Rust overview fallback does not support TIFF compression code {other}; install gdal_translate for full COG support"
        ))),
    }
}

fn undo_horizontal_differencing(buf: &mut [u8], width: usize, height: usize, bands: usize) {
    let row_bytes = width * bands;
    for y in 0..height {
        let row_start = y * row_bytes;
        if row_start + row_bytes > buf.len() {
            break;
        }
        let row = &mut buf[row_start..row_start + row_bytes];
        for i in bands..row_bytes {
            row[i] = row[i].wrapping_add(row[i - bands]);
        }
    }
}

struct IfdEntry {
    tag: u16,
    field_type: u16,
    count: u64,
    value_offset: u64,
    inline_bytes: [u8; 8],
    is_big: bool,
}

fn parse_ifd(data: &[u8], offset: u64, le: bool, is_big: bool) -> Result<Vec<IfdEntry>> {
    let pos = offset as usize;
    let (num_entries, mut cur) = if is_big {
        (read_u64(data, pos, le)? as usize, pos + 8)
    } else {
        (usize::from(read_u16(data, pos, le)?), pos + 2)
    };

    let entry_size = if is_big { 20 } else { 12 };
    let mut entries = Vec::with_capacity(num_entries);
    for _ in 0..num_entries {
        if cur + entry_size > data.len() {
            return Err(GehiError::invalid_input("Truncated TIFF IFD entry"));
        }
        let tag = read_u16(data, cur, le)?;
        let field_type = read_u16(data, cur + 2, le)?;
        let (count, value_offset, inline_bytes) = if is_big {
            let cnt = read_u64(data, cur + 4, le)?;
            let mut inline = [0u8; 8];
            inline.copy_from_slice(&data[cur + 12..cur + 20]);
            let val_off = read_u64(data, cur + 12, le)?;
            (cnt, val_off, inline)
        } else {
            let cnt = u64::from(read_u32(data, cur + 4, le)?);
            let mut inline = [0u8; 8];
            inline[..4].copy_from_slice(&data[cur + 8..cur + 12]);
            let val_off = u64::from(read_u32(data, cur + 8, le)?);
            (cnt, val_off, inline)
        };
        entries.push(IfdEntry {
            tag,
            field_type,
            count,
            value_offset,
            inline_bytes,
            is_big,
        });
        cur += entry_size;
    }
    Ok(entries)
}

fn type_byte_size(field_type: u16) -> Option<usize> {
    match field_type {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 => Some(4),
        5 | 10 | 12 | 16 | 17 | 18 => Some(8),
        _ => None,
    }
}

fn entry_raw_slice<'a>(entry: &'a IfdEntry, data: &'a [u8]) -> Result<&'a [u8]> {
    let elem_sz = type_byte_size(entry.field_type).ok_or_else(|| {
        GehiError::invalid_input(format!("Unsupported TIFF field type {}", entry.field_type))
    })?;
    let total = (entry.count as usize)
        .checked_mul(elem_sz)
        .ok_or_else(|| GehiError::invalid_input("TIFF tag size overflow"))?;
    let inline_cap = if entry.is_big { 8 } else { 4 };
    if total <= inline_cap {
        Ok(&entry.inline_bytes[..total])
    } else {
        let start = entry.value_offset as usize;
        if start.saturating_add(total) > data.len() {
            return Err(GehiError::invalid_input(
                "TIFF tag value offset out of bounds",
            ));
        }
        Ok(&data[start..start + total])
    }
}

fn get_u64_tag(entries: &[IfdEntry], tag: u16, data: &[u8], le: bool) -> Result<Option<u64>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let val = match e.field_type {
        3 => u64::from(read_u16(slice, 0, le)?),
        4 => u64::from(read_u32(slice, 0, le)?),
        16 => read_u64(slice, 0, le)?,
        other => {
            return Err(GehiError::invalid_input(format!(
                "Unexpected scalar integer TIFF field type {other} for tag {tag}"
            )));
        }
    };
    Ok(Some(val))
}

fn get_u64_array_tag(entries: &[IfdEntry], tag: u16, data: &[u8], le: bool) -> Result<Vec<u64>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(Vec::new());
    };
    let slice = entry_raw_slice(e, data)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let v = match e.field_type {
            3 => u64::from(read_u16(slice, i * 2, le)?),
            4 => u64::from(read_u32(slice, i * 4, le)?),
            16 => read_u64(slice, i * 8, le)?,
            other => {
                return Err(GehiError::invalid_input(format!(
                    "Unexpected integer array TIFF field type {other} for tag {tag}"
                )));
            }
        };
        out.push(v);
    }
    Ok(out)
}

fn get_u16_array_tag(
    entries: &[IfdEntry],
    tag: u16,
    data: &[u8],
    le: bool,
) -> Result<Option<Vec<u16>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        out.push(read_u16(slice, i * 2, le)?);
    }
    Ok(Some(out))
}

fn get_f64_array_tag(
    entries: &[IfdEntry],
    tag: u16,
    data: &[u8],
    le: bool,
) -> Result<Option<Vec<f64>>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let cnt = e.count as usize;
    let mut out = Vec::with_capacity(cnt);
    for i in 0..cnt {
        let bits = read_u64(slice, i * 8, le)?;
        out.push(f64::from_bits(bits));
    }
    Ok(Some(out))
}

fn get_ascii_tag(entries: &[IfdEntry], tag: u16, data: &[u8]) -> Result<Option<String>> {
    let Some(e) = entries.iter().find(|e| e.tag == tag) else {
        return Ok(None);
    };
    let slice = entry_raw_slice(e, data)?;
    let trimmed = slice.strip_suffix(&[0]).unwrap_or(slice);
    Ok(Some(String::from_utf8_lossy(trimmed).into_owned()))
}

fn read_u16(data: &[u8], off: usize, le: bool) -> Result<u16> {
    if off + 2 > data.len() {
        return Err(GehiError::invalid_input("Unexpected EOF reading TIFF u16"));
    }
    let b = [data[off], data[off + 1]];
    Ok(if le {
        u16::from_le_bytes(b)
    } else {
        u16::from_be_bytes(b)
    })
}

fn read_u32(data: &[u8], off: usize, le: bool) -> Result<u32> {
    if off + 4 > data.len() {
        return Err(GehiError::invalid_input("Unexpected EOF reading TIFF u32"));
    }
    let b = [data[off], data[off + 1], data[off + 2], data[off + 3]];
    Ok(if le {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    })
}

fn read_u64(data: &[u8], off: usize, le: bool) -> Result<u64> {
    if off + 8 > data.len() {
        return Err(GehiError::invalid_input("Unexpected EOF reading TIFF u64"));
    }
    let b = [
        data[off],
        data[off + 1],
        data[off + 2],
        data[off + 3],
        data[off + 4],
        data[off + 5],
        data[off + 6],
        data[off + 7],
    ];
    Ok(if le {
        u64::from_le_bytes(b)
    } else {
        u64::from_be_bytes(b)
    })
}
