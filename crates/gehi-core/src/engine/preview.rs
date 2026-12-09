//! Streaming O(preview_pixels) preview buffer updated stripe-by-stripe with OOM protection.

use crate::error::{GehiError, Result};
use crate::raster::{RasterGridSpec, RgbTile, TILE_SIZE};
use crate::tile::{Aoi, KeyholeTile};

/// Streaming O(preview_pixels) preview buffer updated stripe-by-stripe so preview generation
/// never forces full-raster allocation in memory.
pub(crate) struct PreviewAccumulator {
    pub(crate) grid: RasterGridSpec,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bands: usize,
    pub(crate) data: Vec<u8>,
}

impl PreviewAccumulator {
    pub(crate) fn new(
        grid: RasterGridSpec,
        bands: usize,
        max_edge: u32,
        max_raster_bytes: u64,
    ) -> Result<Self> {
        let max_edge = max_edge.max(1);
        let longest = grid.width.max(grid.height);
        let (width, height) = if longest <= max_edge {
            (grid.width, grid.height)
        } else {
            let scale = f64::from(max_edge) / f64::from(longest);
            (
                ((f64::from(grid.width) * scale).round() as u32).max(1),
                ((f64::from(grid.height) * scale).round() as u32).max(1),
            )
        };

        let buf_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|v| v.checked_mul(bands))
            .ok_or_else(|| GehiError::budget_exceeded("PreviewAccumulator buffer size overflow"))?;
        if (buf_len as u64) > max_raster_bytes {
            return Err(GehiError::budget_exceeded(format!(
                "PreviewAccumulator requires {buf_len} bytes ({width}x{height}x{bands}), exceeding max_raster_bytes ({max_raster_bytes})"
            )));
        }

        Ok(Self {
            grid,
            width,
            height,
            bands,
            data: vec![0u8; buf_len],
        })
    }

    pub(crate) fn ingest_stripe(
        &mut self,
        stripe_row: usize,
        tiles: &[(KeyholeTile, &RgbTile)],
        clip_aoi: Option<&Aoi>,
    ) {
        let stripe_py0 = stripe_row * TILE_SIZE;
        let stripe_h = ((self.grid.height as usize).saturating_sub(stripe_py0)).min(TILE_SIZE);
        if stripe_h == 0 {
            return;
        }
        let stripe_py1 = stripe_py0 + stripe_h;
        let scale_x = f64::from(self.grid.width) / f64::from(self.width);
        let scale_y = f64::from(self.grid.height) / f64::from(self.height);

        // Precompute tile global pixel bounding boxes for fast lookup.
        let placed: Vec<(i64, i64, &RgbTile)> = tiles
            .iter()
            .map(|(t, rgb)| {
                let (tx, ty) = self.grid.tile_top_left_global_px(t);
                (tx, ty, *rgb)
            })
            .collect();

        for dy in 0..self.height {
            let src_py = (((f64::from(dy) + 0.5) * scale_y).floor() as usize)
                .min(self.grid.height as usize - 1);
            if src_py < stripe_py0 || src_py >= stripe_py1 {
                continue;
            }
            let gy = self.grid.raster_y0 + src_py as i64;
            let dst_row_off = (dy as usize) * (self.width as usize) * self.bands;

            for dx in 0..self.width {
                let src_px = (((f64::from(dx) + 0.5) * scale_x).floor() as usize)
                    .min(self.grid.width as usize - 1);
                if let Some(aoi) = clip_aoi {
                    let (lon, lat) = self.grid.pixel_center_lon_lat(src_px as u32, src_py as u32);
                    if !aoi.contains_point(lon, lat) {
                        continue;
                    }
                }
                let gx = self.grid.raster_x0 + src_px as i64;

                if let Some((tx, ty, rgb)) = placed.iter().find(|(tx, ty, _)| {
                    gx >= *tx
                        && gx < *tx + TILE_SIZE as i64
                        && gy >= *ty
                        && gy < *ty + TILE_SIZE as i64
                }) {
                    let px = rgb.pixel((gx - *tx) as usize, (gy - *ty) as usize);
                    let out_idx = dst_row_off + (dx as usize) * self.bands;
                    self.data[out_idx] = px[0];
                    self.data[out_idx + 1] = px[1];
                    self.data[out_idx + 2] = px[2];
                    if self.bands == 4 {
                        self.data[out_idx + 3] = 255;
                    }
                }
            }
        }
    }
}
