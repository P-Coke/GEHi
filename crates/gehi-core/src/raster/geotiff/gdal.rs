use super::{TAG_MODEL_PIXEL_SCALE, TAG_MODEL_TIEPOINT};
use crate::error::{GehiError, Result};
pub use crate::gdal::discover_gdalwarp;
use crate::gdal::{discover_gdalinfo, validate_safe_cli_path};
use crate::tile::BBox;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;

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
