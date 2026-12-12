use super::{
    WAYBACK_MAX_ZOOM, WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_WORLD_SPAN, WaybackDownloadOptions,
    aoi_to_xyz_tiles, epsg3857_to_lon_lat, lon_lat_to_epsg3857,
};
use crate::error::{GehiError, Result};
use crate::raster::{Compression, TILE_SIZE};
use crate::tile::{Aoi, BBox};
use std::path::Path;

pub(super) struct WaybackPreviewAccumulator {
    src_width: usize,
    src_height: usize,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bands: usize,
    pub(super) data: Vec<u8>,
}

impl WaybackPreviewAccumulator {
    pub(super) fn new(
        src_width: u32,
        src_height: u32,
        bands: usize,
        max_edge: u32,
        max_raster_bytes: u64,
    ) -> Result<Self> {
        let max_dim = src_width.max(src_height).max(1);
        let (pw, ph) = if max_dim <= max_edge {
            (src_width.max(1), src_height.max(1))
        } else {
            let scale = f64::from(max_edge) / f64::from(max_dim);
            (
                ((f64::from(src_width) * scale).round() as u32).max(1),
                ((f64::from(src_height) * scale).round() as u32).max(1),
            )
        };
        let len = (pw as usize)
            .checked_mul(ph as usize)
            .and_then(|v| v.checked_mul(bands))
            .ok_or_else(|| GehiError::budget_exceeded("Wayback preview buffer size overflow"))?;
        if max_raster_bytes > 0 && (len as u64) > max_raster_bytes {
            return Err(GehiError::budget_exceeded(format!(
                "Wayback preview requires {len} bytes ({pw}x{ph}x{bands}), exceeding max_raster_bytes ({max_raster_bytes})"
            )));
        }
        Ok(Self {
            src_width: src_width as usize,
            src_height: src_height as usize,
            width: pw,
            height: ph,
            bands,
            data: vec![0u8; len],
        })
    }

    pub(super) fn ingest_stripe(&mut self, stripe_y0: usize, stripe_h: usize, stripe_buf: &[u8]) {
        if stripe_h == 0 || self.src_width == 0 || self.src_height == 0 {
            return;
        }
        let stripe_y1 = stripe_y0 + stripe_h;
        let pw = self.width as usize;
        let ph = self.height as usize;
        let scale_x = self.src_width as f64 / pw as f64;
        let scale_y = self.src_height as f64 / ph as f64;

        for dy in 0..ph {
            let sy = ((((dy as f64) + 0.5) * scale_y).floor() as usize).min(self.src_height - 1);
            if sy < stripe_y0 || sy >= stripe_y1 {
                continue;
            }
            let local_y = sy - stripe_y0;
            for dx in 0..pw {
                let sx = ((((dx as f64) + 0.5) * scale_x).floor() as usize).min(self.src_width - 1);
                let src_i = (local_y * self.src_width + sx) * self.bands;
                let dst_i = (dy * pw + dx) * self.bands;
                self.data[dst_i..dst_i + self.bands]
                    .copy_from_slice(&stripe_buf[src_i..src_i + self.bands]);
            }
        }
    }
}

pub(super) struct WebMercatorGridSpec {
    pub(super) pixel_size_m: f64,
    pub(super) raster_x0: i64,
    pub(super) raster_x1: i64,
    pub(super) raster_y0: i64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) origin_x: f64,
    pub(super) origin_y: f64,
    pub(super) geotransform: [f64; 6],
}

impl WebMercatorGridSpec {
    pub(super) fn from_bbox(bbox: &BBox, z: u8) -> Result<Self> {
        Self::from_bbox_inner(bbox, z, false)
    }

    pub(super) fn from_bbox_snapped_to_tiles(bbox: &BBox, z: u8) -> Result<Self> {
        Self::from_bbox_inner(bbox, z, true)
    }

    fn from_bbox_inner(bbox: &BBox, z: u8, snap_to_tiles: bool) -> Result<Self> {
        if z > WAYBACK_MAX_ZOOM {
            return Err(GehiError::invalid_input(format!(
                "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
            )));
        }
        if bbox.is_antimeridian_crossing() {
            return Err(GehiError::invalid_input(
                "EPSG:3857 GeoTIFF export does not support antimeridian-crossing bounding boxes directly; split the AOI across +/-180",
            ));
        }

        let global_px: u64 = (TILE_SIZE as u64) << z;
        let global_px_i64 = global_px as i64;
        let pixel_size_m = WEB_MERCATOR_WORLD_SPAN / (global_px as f64);

        let (min_mx, min_my) = lon_lat_to_epsg3857(bbox.west, bbox.south);
        let (max_mx, max_my) = lon_lat_to_epsg3857(bbox.east, bbox.north);

        let mut raster_x0 = (((min_mx + WEB_MERCATOR_HALF_WORLD) / pixel_size_m).floor() as i64)
            .clamp(0, global_px_i64 - 1);
        let mut raster_x1 = (((max_mx + WEB_MERCATOR_HALF_WORLD) / pixel_size_m).ceil() as i64)
            .clamp(raster_x0 + 1, global_px_i64);

        let mut raster_y0 = (((WEB_MERCATOR_HALF_WORLD - max_my) / pixel_size_m).floor() as i64)
            .clamp(0, global_px_i64 - 1);
        let mut raster_y1 = (((WEB_MERCATOR_HALF_WORLD - min_my) / pixel_size_m).ceil() as i64)
            .clamp(raster_y0 + 1, global_px_i64);

        if snap_to_tiles {
            let ts = TILE_SIZE as i64;
            raster_x0 = (raster_x0 / ts) * ts;
            raster_x1 = (((raster_x1 + ts - 1) / ts) * ts).min(global_px_i64);
            raster_y0 = (raster_y0 / ts) * ts;
            raster_y1 = (((raster_y1 + ts - 1) / ts) * ts).min(global_px_i64);
        }

        let width = u32::try_from(raster_x1 - raster_x0).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Wayback raster width {} exceeds u32::MAX at zoom {z}",
                raster_x1 - raster_x0
            ))
        })?;
        let height = u32::try_from(raster_y1 - raster_y0).map_err(|_| {
            GehiError::budget_exceeded(format!(
                "Wayback raster height {} exceeds u32::MAX at zoom {z}",
                raster_y1 - raster_y0
            ))
        })?;

        let origin_x = -WEB_MERCATOR_HALF_WORLD + (raster_x0 as f64) * pixel_size_m;
        let origin_y = WEB_MERCATOR_HALF_WORLD - (raster_y0 as f64) * pixel_size_m;
        let geotransform = [origin_x, pixel_size_m, 0.0, origin_y, 0.0, -pixel_size_m];

        Ok(Self {
            pixel_size_m,
            raster_x0,
            raster_x1,
            raster_y0,
            width,
            height,
            origin_x,
            origin_y,
            geotransform,
        })
    }

    pub(super) fn bounds_epsg3857(&self) -> BBox {
        let east = self.origin_x + f64::from(self.width) * self.pixel_size_m;
        let south = self.origin_y - f64::from(self.height) * self.pixel_size_m;
        BBox {
            west: self.origin_x,
            south,
            east,
            north: self.origin_y,
        }
    }

    pub(super) fn tiles_across(&self) -> usize {
        (self.width as usize).div_ceil(TILE_SIZE)
    }

    pub(super) fn tiles_down(&self) -> usize {
        (self.height as usize).div_ceil(TILE_SIZE)
    }

    pub(super) fn pixel_center_lon_lat(&self, px: u32, py: u32) -> (f64, f64) {
        let mx = self.origin_x + (f64::from(px) + 0.5) * self.pixel_size_m;
        let my = self.origin_y - (f64::from(py) + 0.5) * self.pixel_size_m;
        epsg3857_to_lon_lat(mx, my)
    }
}

pub(super) fn compute_wayback_recommended_zoom(
    aoi: &Aoi,
    current_zoom: u8,
    max_tiles: usize,
) -> Option<u8> {
    if max_tiles == 0 {
        return None;
    }
    for z in (0..current_zoom).rev() {
        if let Ok(tiles) = aoi_to_xyz_tiles(aoi, z)
            && tiles.len() <= max_tiles
        {
            return Some(z);
        }
    }
    Some(0)
}

pub(super) fn validate_wayback_outputs_overwrite(
    out_path: &Path,
    opts: &WaybackDownloadOptions,
) -> Result<()> {
    if opts.overwrite {
        return Ok(());
    }
    if out_path.exists() {
        return Err(GehiError::io(format!(
            "Output file '{}' already exists (pass overwrite=true to replace)",
            out_path.display()
        )));
    }
    if opts.world_file {
        let tfw = out_path.with_extension("tfw");
        if tfw.exists() {
            return Err(GehiError::io(format!(
                "World file '{}' already exists (pass overwrite=true to replace)",
                tfw.display()
            )));
        }
    }
    if let Some(ref preview) = opts.preview_png
        && preview.exists()
    {
        return Err(GehiError::io(format!(
            "Preview PNG '{}' already exists (pass overwrite=true to replace)",
            preview.display()
        )));
    }
    if opts.write_provenance || opts.provenance_path.is_some() {
        let prov = opts
            .provenance_path
            .clone()
            .unwrap_or_else(|| out_path.with_extension("provenance.json"));
        if prov.exists() {
            return Err(GehiError::io(format!(
                "Provenance JSON '{}' already exists (pass overwrite=true to replace)",
                prov.display()
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_wayback_geotiff_args(
    out_path: &Path,
    compression: Compression,
    alpha: bool,
    overwrite: bool,
) -> Result<()> {
    if !overwrite && out_path.exists() {
        return Err(GehiError::io(format!(
            "Output file '{}' already exists (pass overwrite=true to replace)",
            out_path.display()
        )));
    }

    if alpha && matches!(compression, Compression::Jpeg { .. }) {
        return Err(GehiError::invalid_input(
            "JPEG-in-TIFF compression does not support 4-band RGBA alpha masks; use 3-band RGB or switch to Deflate/Zstd/Lzw",
        ));
    }

    if let Compression::Jpeg { quality } = compression
        && !(1..=100).contains(&quality)
    {
        return Err(GehiError::invalid_input(format!(
            "JPEG quality must be in 1..=100, got {quality}"
        )));
    }

    Ok(())
}
