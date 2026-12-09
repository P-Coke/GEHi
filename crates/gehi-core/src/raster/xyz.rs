use crate::error::{GehiError, Result};
use crate::raster::decode::{RgbTile, TILE_SIZE};
use crate::tile::{BBox, KeyholeTile, MAX_LEVEL};
use std::f64::consts::PI;

/// Computes the geographic EPSG:4326 bounding box `(west, south, east, north)` of a Web Mercator
/// (EPSG:3857) XYZ slippy tile `(z, x, y)`.
pub fn xyz_tile_bounds(z: u8, x: u32, y: u32) -> Result<BBox> {
    validate_xyz(z, x, y)?;
    let scale = (1u64 << z) as f64;
    let west = (f64::from(x) / scale) * 360.0 - 180.0;
    let east = (f64::from(x + 1) / scale) * 360.0 - 180.0;
    let north = (PI * (1.0 - 2.0 * f64::from(y) / scale))
        .sinh()
        .atan()
        .to_degrees();
    let south = (PI * (1.0 - 2.0 * f64::from(y + 1) / scale))
        .sinh()
        .atan()
        .to_degrees();
    BBox::new(west, south, east, north)
}

/// Renders a 256x256 RGBA8 Web Mercator (EPSG:3857) XYZ slippy tile `(z, x, y)` by bilinearly
/// reprojecting from one or more Keyhole Plate Carrée (EPSG:4326) [`RgbTile`]s.
///
/// Pixels not covered by any supplied Keyhole tile remain transparent (`[0, 0, 0, 0]`).
/// When multiple tiles cover the same point (e.g. mixed native and parent-fallback levels),
/// the highest-resolution (largest `level`) tile is sampled.
pub fn render_xyz_rgba(
    z: u8,
    x: u32,
    y: u32,
    tiles: &[(KeyholeTile, &RgbTile)],
) -> Result<Vec<u8>> {
    validate_xyz(z, x, y)?;

    let mut rgba = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
    if tiles.is_empty() {
        return Ok(rgba);
    }

    struct PreparedTile<'a> {
        level: u8,
        row: f64,
        col: f64,
        size: f64,
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        data: &'a [u8],
    }

    let mut prepared: Vec<PreparedTile<'_>> = Vec::with_capacity(tiles.len());
    for (tile, rgb) in tiles {
        let b = tile.bounds();
        prepared.push(PreparedTile {
            level: tile.level,
            row: f64::from(tile.row),
            col: f64::from(tile.col),
            size: (1u64 << tile.level) as f64,
            west: b.west,
            south: b.south,
            east: b.east,
            north: b.north,
            data: rgb.as_slice(),
        });
    }
    // Finest resolution first so native tiles take priority over coarser fallback ancestors.
    prepared.sort_by_key(|a| std::cmp::Reverse(a.level));

    let scale = (1u64 << z) as f64;
    let x_f = f64::from(x);
    let y_f = f64::from(y);

    // Precompute longitudes for all 256 columns.
    let mut lons = [0.0f64; TILE_SIZE];
    for (px, slot) in lons.iter_mut().enumerate() {
        *slot = ((x_f + (px as f64 + 0.5) / 256.0) / scale) * 360.0 - 180.0;
    }

    for py in 0..TILE_SIZE {
        let lat = (PI * (1.0 - 2.0 * (y_f + (py as f64 + 0.5) / 256.0) / scale))
            .sinh()
            .atan()
            .to_degrees();
        let row_off = py * TILE_SIZE * 4;

        for (px, &lon) in lons.iter().enumerate() {
            let Some(src) = prepared
                .iter()
                .find(|t| lon >= t.west && lon <= t.east && lat >= t.south && lat <= t.north)
            else {
                continue;
            };

            let fx = (((lon + 180.0) / 360.0) * src.size - src.col) * 256.0 - 0.5;
            let fy = (src.row + 1.0 - ((lat + 180.0) / 360.0) * src.size) * 256.0 - 0.5;

            let ix = fx.floor();
            let iy = fy.floor();
            let tx = fx - ix;
            let ty = fy - iy;

            let x0 = ix.clamp(0.0, 255.0) as usize;
            let x1 = (ix + 1.0).clamp(0.0, 255.0) as usize;
            let y0 = iy.clamp(0.0, 255.0) as usize;
            let y1 = (iy + 1.0).clamp(0.0, 255.0) as usize;

            let i00 = (y0 * TILE_SIZE + x0) * 3;
            let i10 = (y0 * TILE_SIZE + x1) * 3;
            let i01 = (y1 * TILE_SIZE + x0) * 3;
            let i11 = (y1 * TILE_SIZE + x1) * 3;

            let dst_idx = row_off + px * 4;
            for c in 0..3 {
                let top = src.data[i00 + c] as f64 * (1.0 - tx) + src.data[i10 + c] as f64 * tx;
                let bot = src.data[i01 + c] as f64 * (1.0 - tx) + src.data[i11 + c] as f64 * tx;
                rgba[dst_idx + c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
            rgba[dst_idx + 3] = 255;
        }
    }

    Ok(rgba)
}

/// Encodes an interleaved RGBA8 pixel buffer into an in-memory PNG byte vector.
pub fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(GehiError::invalid_input(
            "encode_rgba_png requires positive width and height",
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| GehiError::budget_exceeded("RGBA PNG buffer size overflow"))?;
    if rgba.len() != expected {
        return Err(GehiError::invalid_input(format!(
            "Expected {expected} RGBA bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| GehiError::io(format!("PNG header encode failed: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| GehiError::io(format!("PNG image encode failed: {e}")))?;
        writer
            .finish()
            .map_err(|e| GehiError::io(format!("PNG finalize failed: {e}")))?;
    }
    Ok(out)
}

fn validate_xyz(z: u8, x: u32, y: u32) -> Result<()> {
    if z > MAX_LEVEL {
        return Err(GehiError::invalid_input(format!(
            "XYZ zoom level {z} exceeds MAX_LEVEL ({MAX_LEVEL})"
        )));
    }
    let limit = 1u64 << z;
    if u64::from(x) >= limit || u64::from(y) >= limit {
        return Err(GehiError::invalid_input(format!(
            "XYZ tile ({z}/{x}/{y}) out of bounds (0..{})",
            limit - 1
        )));
    }
    Ok(())
}
