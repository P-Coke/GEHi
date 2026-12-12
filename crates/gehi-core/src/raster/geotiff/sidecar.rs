use super::RasterGridSpec;
use super::writer::persist_named_temp;
use crate::error::{GehiError, Result};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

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
