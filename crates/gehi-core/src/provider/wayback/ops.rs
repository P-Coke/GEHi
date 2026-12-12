use super::grid::{WebMercatorGridSpec, compute_wayback_recommended_zoom};
use super::{
    GeoCrs, WaybackClient, WaybackPlanReport, WaybackRasterBuffer, WaybackRelease, WaybackTile,
    aoi_to_xyz_tiles, select_wayback_release,
};
use crate::engine::{DateMatchPolicy, DumpReport};
use crate::error::{GehiError, Result};
use crate::fs_util::{validate_relative_template, write_json_atomic};
use crate::raster::{TILE_SIZE, validate_and_decode_jpeg};
use crate::tile::{Aoi, PackedDate};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

const ESTIMATED_WAYBACK_TILE_BYTES: u64 = 18_000;

impl WaybackClient {
    /// Zero-tile-HTTP dry-run plan for an Esri Wayback download over `aoi` at zoom `z`.
    ///
    /// Fetches (or reads from cache) `waybackconfig.json`, resolves the matching release,
    /// counts cached vs. network tiles, and enforces optional `max_tiles` budget estimation.
    pub async fn plan_download(
        &self,
        aoi: &Aoi,
        z: u8,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        max_tiles: Option<usize>,
    ) -> Result<WaybackPlanReport> {
        let releases = self.fetch_releases(false).await?;
        let release =
            select_wayback_release(&releases, target_date, match_policy, max_date_diff_days)?;
        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
        let total_tiles = xyz_tiles.len();

        let mut cached_tiles = 0usize;
        for &tile in &xyz_tiles {
            if self.is_tile_cached(release, tile).await {
                cached_tiles += 1;
            }
        }
        let network_tiles = total_tiles.saturating_sub(cached_tiles);
        let budget_exceeded = max_tiles.is_some_and(|limit| limit > 0 && total_tiles > limit);
        let recommended_zoom = if budget_exceeded {
            max_tiles.and_then(|limit| compute_wayback_recommended_zoom(aoi, z, limit))
        } else {
            None
        };

        Ok(WaybackPlanReport {
            source: "wayback".to_owned(),
            zoom: z,
            release_num: release.release_num,
            release_date: release.release_date.to_iso(),
            item_title: release.item_title.clone(),
            target_date: target_date.map(PackedDate::to_iso),
            match_policy,
            total_tiles,
            cached_tiles,
            network_tiles,
            estimated_bytes: (network_tiles as u64).saturating_mul(ESTIMATED_WAYBACK_TILE_BYTES),
            raster_width: grid.width,
            raster_height: grid.height,
            pixel_size_m: grid.pixel_size_m,
            bounds: grid.bounds_epsg3857(),
            bounds_wgs84: aoi.bounds(),
            crs: GeoCrs::Epsg3857.as_str().to_owned(),
            budget_exceeded,
            max_tiles,
            recommended_zoom,
        })
    }

    /// Concurrently fetches AOI tiles for `release` at zoom `z` and composites an in-memory
    /// native `EPSG:3857` RGB8/RGBA8 [`WaybackRasterBuffer`], enforcing `max_raster_bytes` before
    /// allocation.
    pub async fn read_array(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        alpha: bool,
        clip_aoi: bool,
        max_raster_bytes: u64,
    ) -> Result<WaybackRasterBuffer> {
        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if xyz_tiles.is_empty() {
            return Err(GehiError::no_data(format!(
                "AOI produced zero Wayback tiles at zoom {z}"
            )));
        }

        let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
        let bands: usize = if alpha { 4 } else { 3 };
        let buf_len = (grid.width as usize)
            .checked_mul(grid.height as usize)
            .and_then(|v| v.checked_mul(bands))
            .ok_or_else(|| GehiError::budget_exceeded("Wayback raster buffer size overflow"))?;
        if max_raster_bytes > 0 && (buf_len as u64) > max_raster_bytes {
            return Err(GehiError::budget_exceeded(format!(
                "WaybackRasterBuffer requires {buf_len} bytes ({}x{}x{bands}), exceeding max_raster_bytes ({max_raster_bytes})",
                grid.width, grid.height
            ))
            .with_hint(
                "Use download_geotiff for streaming O(width) disk output, lower zoom, or raise max_raster_bytes.",
            ));
        }

        let fetched = self
            .fetch_tiles_concurrent(release, &xyz_tiles, true)
            .await?;
        let total_tiles = xyz_tiles.len();
        let resolved_tiles = fetched.len();
        let missing_tiles = total_tiles.saturating_sub(resolved_tiles);

        let mut decoded = Vec::with_capacity(fetched.len());
        for (tile, jpeg) in fetched {
            decoded.push((tile, validate_and_decode_jpeg(&jpeg)?));
        }

        let width = grid.width as usize;
        let height = grid.height as usize;
        let mut data = vec![0u8; buf_len];

        for (tile, rgb) in &decoded {
            let tile_x = i64::from(tile.x) * (TILE_SIZE as i64);
            let tile_y = i64::from(tile.y) * (TILE_SIZE as i64);

            let ox0 = tile_x.max(grid.raster_x0);
            let ox1 = (tile_x + TILE_SIZE as i64).min(grid.raster_x1);
            let oy0 = tile_y.max(grid.raster_y0);
            let oy1 = (tile_y + TILE_SIZE as i64).min(grid.raster_y0 + i64::from(grid.height));
            if ox0 >= ox1 || oy0 >= oy1 {
                continue;
            }

            let src_x0 = (ox0 - tile_x) as usize;
            let dst_x0 = (ox0 - grid.raster_x0) as usize;
            let copy_w = (ox1 - ox0) as usize;

            for gy in oy0..oy1 {
                let src_y = (gy - tile_y) as usize;
                let dst_y = (gy - grid.raster_y0) as usize;
                let src_row_base = (src_y * TILE_SIZE + src_x0) * 3;
                let dst_row_base = (dst_y * width + dst_x0) * bands;
                if bands == 3 {
                    data[dst_row_base..dst_row_base + copy_w * 3]
                        .copy_from_slice(&rgb.data[src_row_base..src_row_base + copy_w * 3]);
                } else {
                    let src_slice = &rgb.data[src_row_base..src_row_base + copy_w * 3];
                    let dst_slice = &mut data[dst_row_base..dst_row_base + copy_w * 4];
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

        if clip_aoi && matches!(aoi, Aoi::Geometry { .. }) {
            for py in 0..height {
                let row_off = py * width * bands;
                for px in 0..width {
                    let idx = row_off + px * bands;
                    if bands == 4 && data[idx + 3] == 0 {
                        continue;
                    }
                    let (lon, lat) = grid.pixel_center_lon_lat(px as u32, py as u32);
                    if !aoi.contains_point(lon, lat) {
                        data[idx] = 0;
                        data[idx + 1] = 0;
                        data[idx + 2] = 0;
                        if bands == 4 {
                            data[idx + 3] = 0;
                        }
                    }
                }
            }
        }

        Ok(WaybackRasterBuffer {
            width: grid.width,
            height: grid.height,
            bands,
            data,
            geotransform: grid.geotransform,
            bounds: grid.bounds_epsg3857(),
            crs: GeoCrs::Epsg3857.as_str().to_owned(),
            release_num: release.release_num,
            release_date: release.release_date.to_iso(),
            total_tiles,
            resolved_tiles,
            missing_tiles,
        })
    }

    /// Concurrently downloads raw Wayback JPEG tiles for `aoi` at zoom `z` and writes them into
    /// `out_dir` using `format_template` (default `"{z}/{x}/{y}.jpg"`), plus optional `manifest.json`.
    #[allow(clippy::too_many_arguments)]
    pub async fn dump_tiles(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_dir: impl AsRef<Path>,
        format_template: Option<&str>,
        write_manifest: bool,
        max_tiles: Option<usize>,
    ) -> Result<DumpReport> {
        let started = Instant::now();
        let out_dir = out_dir.as_ref().to_path_buf();
        let template = format_template.unwrap_or("{z}/{x}/{y}.jpg").trim();
        validate_relative_template(template)?;

        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if let Some(limit) = max_tiles
            && limit > 0
            && xyz_tiles.len() > limit
        {
            return Err(GehiError::budget_exceeded(format!(
                "Wayback dump requires {} tiles at zoom {z}, exceeding max_tiles ({limit})",
                xyz_tiles.len()
            )));
        }

        std::fs::create_dir_all(&out_dir)?;

        let mut cached_flags = Vec::with_capacity(xyz_tiles.len());
        for &tile in &xyz_tiles {
            cached_flags.push(self.is_tile_cached(release, tile).await);
        }
        let fetched = self
            .fetch_tiles_concurrent(release, &xyz_tiles, true)
            .await?;
        let fetched_map: HashMap<WaybackTile, Vec<u8>> = fetched.into_iter().collect();

        let total_tiles = xyz_tiles.len();
        let mut written_tiles = 0usize;
        let mut cached_tiles = 0usize;
        let mut missing_tiles = 0usize;
        let mut bytes_written = 0u64;
        let mut manifest_entries = Vec::with_capacity(total_tiles);
        let date_iso = release.release_date.to_iso();
        let rel_str = release.release_num.to_string();

        for (tile, was_cached) in xyz_tiles.iter().zip(cached_flags) {
            let Some(jpeg) = fetched_map.get(tile) else {
                missing_tiles += 1;
                continue;
            };
            let rendered = template
                .replace("{z}", &tile.z.to_string())
                .replace("{zoom}", &tile.z.to_string())
                .replace("{x}", &tile.x.to_string())
                .replace("{col}", &tile.x.to_string())
                .replace("{y}", &tile.y.to_string())
                .replace("{row}", &tile.y.to_string())
                .replace("{date}", &date_iso)
                .replace("{release}", &rel_str);
            validate_relative_template(&rendered)?;

            let dest = out_dir.join(&rendered);
            if let Some(parent) = dest.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dest, jpeg)?;
            written_tiles += 1;
            if was_cached {
                cached_tiles += 1;
            }
            bytes_written += jpeg.len() as u64;
            manifest_entries.push(serde_json::json!({
                "source": "wayback",
                "release_num": release.release_num,
                "release_date": date_iso,
                "z": tile.z,
                "x": tile.x,
                "y": tile.y,
                "file": rendered,
            }));
        }

        let manifest_path = if write_manifest {
            let path = out_dir.join("manifest.json");
            let manifest = serde_json::json!({
                "tool": "gehi",
                "version": env!("CARGO_PKG_VERSION"),
                "source": "wayback",
                "release_num": release.release_num,
                "release_date": date_iso,
                "item_title": release.item_title,
                "zoom": z,
                "total_tiles": total_tiles,
                "written_tiles": written_tiles,
                "missing_tiles": missing_tiles,
                "tiles": manifest_entries,
            });
            write_json_atomic(&path, &manifest, true)?;
            Some(path)
        } else {
            None
        };

        Ok(DumpReport {
            out_dir,
            total_tiles,
            written_tiles,
            cached_tiles,
            missing_tiles,
            bytes_written,
            manifest_path,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }
}
