use crate::error::{GehiError, Result};
use crate::raster::decode::{RGB_TILE_BYTES, RgbTile, TILE_SIZE};
use crate::tile::KeyholeTile;
use serde::{Deserialize, Serialize};

/// Resampling filter used when upscaling a cropped parent tile quadrant to 256x256.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResampleMode {
    /// Exact pixel replication (matches `GEHistoricalImagery` `ResizeTile`).
    #[default]
    Nearest,
    /// Pixel-center bilinear interpolation within the cropped sub-quadrant.
    Bilinear,
}

/// Crops the sub-quadrant corresponding to `target_tile` from an ancestor `got_tile`'s 256x256
/// RGB8 buffer and upscales it back to `256x256` RGB8.
///
/// Keyhole rows increase **northward**, while image Y increases **southward** (`y = 0` is North),
/// so `y_start = (dim_scale - 1 - diff_y) * side`.
pub fn crop_and_upscale_parent(
    parent_rgb: &[u8],
    got_tile: &KeyholeTile,
    target_tile: &KeyholeTile,
    mode: ResampleMode,
) -> Result<RgbTile> {
    if parent_rgb.len() != RGB_TILE_BYTES {
        return Err(GehiError::invalid_input(format!(
            "parent_rgb must be exactly {RGB_TILE_BYTES} bytes (256x256x3), got {}",
            parent_rgb.len()
        )));
    }
    if target_tile.level < got_tile.level {
        return Err(GehiError::invalid_input(format!(
            "target_tile level ({}) cannot be coarser than got_tile level ({})",
            target_tile.level, got_tile.level
        )));
    }

    let level_diff = target_tile.level - got_tile.level;
    if level_diff == 0 {
        if target_tile.row != got_tile.row || target_tile.col != got_tile.col {
            return Err(GehiError::invalid_input(format!(
                "Same-level tiles do not match: got ({}, {}) vs target ({}, {})",
                got_tile.row, got_tile.col, target_tile.row, target_tile.col
            )));
        }
        return Ok(RgbTile {
            data: parent_rgb.to_vec(),
        });
    }

    // 256 / 2^8 = 1 pixel minimum sub-quadrant size.
    if level_diff > 8 {
        return Err(GehiError::invalid_input(format!(
            "Fallback level difference {level_diff} exceeds maximum supported 8 (sub-quadrant smaller than 1px)"
        )));
    }

    let dim_scale = 1u32 << level_diff;
    let side = (TILE_SIZE as u32) / dim_scale;

    let base_col = u64::from(got_tile.col) * u64::from(dim_scale);
    let base_row = u64::from(got_tile.row) * u64::from(dim_scale);
    let target_col = u64::from(target_tile.col);
    let target_row = u64::from(target_tile.row);

    if target_col < base_col
        || target_col >= base_col + u64::from(dim_scale)
        || target_row < base_row
        || target_row >= base_row + u64::from(dim_scale)
    {
        return Err(GehiError::invalid_input(format!(
            "got_tile {} (L{}, r={}, c={}) is not an ancestor of target_tile {} (L{}, r={}, c={})",
            got_tile.path,
            got_tile.level,
            got_tile.row,
            got_tile.col,
            target_tile.path,
            target_tile.level,
            target_tile.row,
            target_tile.col
        )));
    }

    let diff_x = (target_col - base_col) as u32;
    let diff_y = (target_row - base_row) as u32;

    let x_start = (diff_x * side) as usize;
    // Keyhole row increases northward; raster y increases southward.
    let y_start = ((dim_scale - 1 - diff_y) * side) as usize;
    let side_usize = side as usize;
    let scale_usize = dim_scale as usize;

    let mut out = vec![0u8; RGB_TILE_BYTES];

    match mode {
        ResampleMode::Nearest => {
            for dst_y in 0..TILE_SIZE {
                let src_y = y_start + (dst_y / scale_usize);
                let dst_row_off = dst_y * TILE_SIZE * 3;
                let src_row_off = src_y * TILE_SIZE * 3;
                for dst_x in 0..TILE_SIZE {
                    let src_x = x_start + (dst_x / scale_usize);
                    let src_idx = src_row_off + src_x * 3;
                    let dst_idx = dst_row_off + dst_x * 3;
                    out[dst_idx] = parent_rgb[src_idx];
                    out[dst_idx + 1] = parent_rgb[src_idx + 1];
                    out[dst_idx + 2] = parent_rgb[src_idx + 2];
                }
            }
        }
        ResampleMode::Bilinear => {
            let max_local = (side_usize - 1) as f64;
            let scale_f = dim_scale as f64;
            for dst_y in 0..TILE_SIZE {
                let fy = (((dst_y as f64 + 0.5) / scale_f) - 0.5).clamp(0.0, max_local);
                let y0 = fy.floor() as usize;
                let y1 = (y0 + 1).min(side_usize - 1);
                let wy = fy - (y0 as f64);
                let sy0 = (y_start + y0) * TILE_SIZE * 3;
                let sy1 = (y_start + y1) * TILE_SIZE * 3;
                let dst_row_off = dst_y * TILE_SIZE * 3;

                for dst_x in 0..TILE_SIZE {
                    let fx = (((dst_x as f64 + 0.5) / scale_f) - 0.5).clamp(0.0, max_local);
                    let x0 = fx.floor() as usize;
                    let x1 = (x0 + 1).min(side_usize - 1);
                    let wx = fx - (x0 as f64);

                    let sx0 = (x_start + x0) * 3;
                    let sx1 = (x_start + x1) * 3;
                    let dst_idx = dst_row_off + dst_x * 3;

                    for c in 0..3 {
                        let c00 = parent_rgb[sy0 + sx0 + c] as f64;
                        let c10 = parent_rgb[sy0 + sx1 + c] as f64;
                        let c01 = parent_rgb[sy1 + sx0 + c] as f64;
                        let c11 = parent_rgb[sy1 + sx1 + c] as f64;

                        let top = c00 * (1.0 - wx) + c10 * wx;
                        let bot = c01 * (1.0 - wx) + c11 * wx;
                        let val = top * (1.0 - wy) + bot * wy;
                        out[dst_idx + c] = val.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
    }

    Ok(RgbTile { data: out })
}
