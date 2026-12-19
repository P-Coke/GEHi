use super::grid::{WebMercatorGridSpec, compute_wayback_recommended_zoom};
use super::{
    GeoCrs, WAYBACK_MAX_ZOOM, WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_MAX_LAT,
    WEB_MERCATOR_WORLD_SPAN, WaybackClient, WaybackPlanReport, WaybackRasterBuffer, WaybackRelease,
    WaybackTile, WaybackTileQuery, aoi_to_xyz_tiles, lon_lat_to_epsg3857, select_wayback_release,
};
use crate::engine::interactive::encode_rendered_pixels;
use crate::engine::resolve::signed_days_diff;
use crate::engine::{
    DateMatchPolicy, DumpReport, EncodedXyzTile, TileIdentifyReport, ViewportQaGrid,
    XyzOutputFormat,
};
use crate::error::{GehiError, Result};
use crate::fs_util::{validate_relative_template, write_json_atomic};
use crate::raster::{RenderedXyzPixels, TILE_SIZE, validate_and_decode_jpeg};
use crate::tile::{Aoi, PackedDate};
use std::collections::{BTreeSet, HashMap};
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
        self.plan_download_with_query(
            aoi,
            z,
            &WaybackTileQuery {
                release_num: None,
                target_date,
                match_policy,
                max_date_diff_days,
            },
            max_tiles,
        )
        .await
    }

    /// Zero-tile-HTTP dry-run plan supporting either explicit `release_num` (`r<num>`) or date match.
    pub async fn plan_download_with_query(
        &self,
        aoi: &Aoi,
        z: u8,
        query: &WaybackTileQuery,
        max_tiles: Option<usize>,
    ) -> Result<WaybackPlanReport> {
        let release = self
            .resolve_release_spec(
                query.release_num,
                query.target_date,
                query.match_policy,
                query.max_date_diff_days,
            )
            .await?;
        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
        let total_tiles = xyz_tiles.len();

        let mut cached_tiles = 0usize;
        for &tile in &xyz_tiles {
            if self.is_tile_cached(&release, tile).await {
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
            target_date: query.target_date.map(PackedDate::to_iso),
            match_policy: query.match_policy,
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

    /// Resolves a Wayback release either by explicit `release_num` or by `(target_date, match_policy)`.
    pub async fn resolve_release_spec(
        &self,
        release_num: Option<u32>,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
    ) -> Result<WaybackRelease> {
        let releases = self.fetch_releases(false).await?;
        if let Some(num) = release_num {
            return releases
                .into_iter()
                .find(|r| r.release_num == num)
                .ok_or_else(|| {
                    GehiError::no_data(format!("Esri Wayback release #{num} not found in catalog"))
                });
        }
        Ok(
            select_wayback_release(&releases, target_date, match_policy, max_date_diff_days)?
                .clone(),
        )
    }

    /// Zero-decode, zero-reencode raw JPEG passthrough for a 256×256 Esri Wayback Web Mercator
    /// (`EPSG:3857`) XYZ tile `(z, x, y)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_xyz_tile_for_query(
        &self,
        release_num: Option<u32>,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        z: u8,
        x: u32,
        y: u32,
    ) -> Result<EncodedXyzTile> {
        self.fetch_xyz_tile_sized(
            release_num,
            target_date,
            match_policy,
            max_date_diff_days,
            z,
            x,
            y,
            256,
            XyzOutputFormat::Jpeg,
            88,
        )
        .await
    }

    /// Fetches a `256×256` (zero-decode raw JPEG passthrough) or `512×512` (2×2 child quad stitched
    /// at `z + 1` and encoded with TurboJPEG SIMD) Esri Wayback XYZ tile.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_xyz_tile_sized(
        &self,
        release_num: Option<u32>,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        z: u8,
        x: u32,
        y: u32,
        tile_size: u32,
        output_format: XyzOutputFormat,
        jpeg_quality: u8,
    ) -> Result<EncodedXyzTile> {
        if tile_size != 256 && tile_size != 512 {
            return Err(GehiError::invalid_input(format!(
                "Unsupported Wayback tile_size {tile_size}; expected 256 or 512"
            )));
        }
        let release = self
            .resolve_release_spec(release_num, target_date, match_policy, max_date_diff_days)
            .await?;
        let base_tile = WaybackTile::new(z, x, y)?;

        if tile_size == 256 {
            let jpeg = self.fetch_tile_jpeg(&release, base_tile).await?;
            let (bytes, content_type) = match output_format {
                XyzOutputFormat::Auto | XyzOutputFormat::Jpeg => (jpeg, "image/jpeg"),
                XyzOutputFormat::Png => {
                    let png_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                        let decoded = validate_and_decode_jpeg(&jpeg)?;
                        let pixels = RenderedXyzPixels {
                            width: TILE_SIZE as u32,
                            height: TILE_SIZE as u32,
                            rgb: decoded.data,
                            alpha: None,
                        };
                        let (out, _, _) =
                            encode_rendered_pixels(&pixels, XyzOutputFormat::Png, 88)?;
                        Ok(out)
                    })
                    .await
                    .map_err(|e| {
                        GehiError::io(format!("Wayback 256px PNG transcode failed: {e}"))
                    })??;
                    (png_bytes, "image/png")
                }
            };
            return Ok(EncodedXyzTile {
                z,
                x,
                y,
                width: TILE_SIZE as u32,
                height: TILE_SIZE as u32,
                bytes,
                content_type,
                has_transparency: false,
                source_tiles: 1,
                actual_dates: vec![release.release_date.to_iso()],
                min_got_level: Some(z),
                max_got_level: Some(z),
                used_default_layer: false,
            });
        }

        let quality = jpeg_quality.clamp(40, 100);
        if z < WAYBACK_MAX_ZOOM {
            let child_z = z + 1;
            let cx0 = x.saturating_mul(2);
            let cy0 = y.saturating_mul(2);
            let children = vec![
                WaybackTile::new(child_z, cx0, cy0)?,
                WaybackTile::new(child_z, cx0 + 1, cy0)?,
                WaybackTile::new(child_z, cx0, cy0 + 1)?,
                WaybackTile::new(child_z, cx0 + 1, cy0 + 1)?,
            ];
            let fetched = self
                .fetch_tiles_concurrent(&release, &children, true)
                .await?;
            if fetched.is_empty() {
                return Err(GehiError::no_data(format!(
                    "No Wayback child tiles found for 512px tile ({z}/{x}/{y}) in release {}",
                    release.release_num
                )));
            }
            let source_tiles = fetched.len();
            let (bytes, content_type, has_transparency) =
                tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str, bool)> {
                    let out_dim = 512usize;
                    let mut rgb = vec![0u8; out_dim * out_dim * 3];
                    let mut alpha = if fetched.len() < 4 {
                        Some(vec![0u8; out_dim * out_dim])
                    } else {
                        None
                    };

                    for (child, jpeg) in fetched {
                        let decoded = validate_and_decode_jpeg(&jpeg)?;
                        let dx = (child.x - cx0) as usize * TILE_SIZE;
                        let dy = (child.y - cy0) as usize * TILE_SIZE;
                        let src = decoded.as_slice();
                        for row in 0..TILE_SIZE {
                            let src_off = row * TILE_SIZE * 3;
                            let dst_off = ((dy + row) * out_dim + dx) * 3;
                            rgb[dst_off..dst_off + TILE_SIZE * 3]
                                .copy_from_slice(&src[src_off..src_off + TILE_SIZE * 3]);
                            if let Some(ref mut mask) = alpha {
                                let m_off = (dy + row) * out_dim + dx;
                                mask[m_off..m_off + TILE_SIZE].fill(255);
                            }
                        }
                    }

                    let pixels = RenderedXyzPixels {
                        width: 512,
                        height: 512,
                        rgb,
                        alpha,
                    };
                    encode_rendered_pixels(&pixels, output_format, quality)
                })
                .await
                .map_err(|e| GehiError::io(format!("Wayback 512px stitch failed: {e}")))??;

            return Ok(EncodedXyzTile {
                z,
                x,
                y,
                width: 512,
                height: 512,
                bytes,
                content_type,
                has_transparency,
                source_tiles,
                actual_dates: vec![release.release_date.to_iso()],
                min_got_level: Some(child_z),
                max_got_level: Some(child_z),
                used_default_layer: false,
            });
        }

        // At max zoom (z == 23), upscale the native 256×256 tile cleanly to 512×512.
        let jpeg = self.fetch_tile_jpeg(&release, base_tile).await?;
        let (bytes, content_type, has_transparency) =
            tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str, bool)> {
                let decoded = validate_and_decode_jpeg(&jpeg)?;
                let src = decoded.as_slice();
                let mut rgb = vec![0u8; 512 * 512 * 3];
                for sy in 0..TILE_SIZE {
                    for sx in 0..TILE_SIZE {
                        let s_off = (sy * TILE_SIZE + sx) * 3;
                        let r = src[s_off];
                        let g = src[s_off + 1];
                        let b = src[s_off + 2];
                        for oy in 0..2 {
                            let row_off = (sy * 2 + oy) * 512 * 3 + sx * 2 * 3;
                            rgb[row_off] = r;
                            rgb[row_off + 1] = g;
                            rgb[row_off + 2] = b;
                            rgb[row_off + 3] = r;
                            rgb[row_off + 4] = g;
                            rgb[row_off + 5] = b;
                        }
                    }
                }
                let pixels = RenderedXyzPixels {
                    width: 512,
                    height: 512,
                    rgb,
                    alpha: None,
                };
                encode_rendered_pixels(&pixels, output_format, quality)
            })
            .await
            .map_err(|e| GehiError::io(format!("Wayback z23 512px upscale failed: {e}")))??;

        Ok(EncodedXyzTile {
            z,
            x,
            y,
            width: 512,
            height: 512,
            bytes,
            content_type,
            has_transparency,
            source_tiles: 1,
            actual_dates: vec![release.release_date.to_iso()],
            min_got_level: Some(z),
            max_got_level: Some(z),
            used_default_layer: false,
        })
    }

    /// Identifies Wayback release metadata and local historical change dates at `(lon, lat, z)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn identify_point_tile(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
        release_num: Option<u32>,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
    ) -> Result<TileIdentifyReport> {
        let effective_zoom = z.min(WAYBACK_MAX_ZOOM);
        let tile = WaybackTile::from_lon_lat(lon, lat, effective_zoom)?;
        let releases = self.fetch_releases(false).await?;
        let release = if let Some(num) = release_num {
            releases
                .iter()
                .find(|r| r.release_num == num)
                .cloned()
                .ok_or_else(|| {
                    GehiError::no_data(format!("Esri Wayback release #{num} not found in catalog"))
                })?
        } else {
            select_wayback_release(&releases, target_date, match_policy, max_date_diff_days)?
                .clone()
        };

        let (local_changes_res, point_meta) = tokio::join!(
            self.query_local_changes_for_tile(&releases, tile),
            self.query_point_metadata(&release, lon, lat, effective_zoom),
        );
        let local_changes = local_changes_res.unwrap_or_default();
        let mut available_dates = BTreeSet::new();
        for rel in &local_changes {
            available_dates.insert(rel.release_date.to_iso());
        }
        available_dates.insert(release.release_date.to_iso());

        let date_diff_days = target_date.map(|td| signed_days_diff(release.release_date, td));
        let tile_id = format!("{}/{}/{}", tile.z, tile.x, tile.y);

        let copyright = if let Some(meta) = point_meta {
            let mut parts: Vec<String> = Vec::new();
            if let Some(prov) = meta.provider {
                parts.push(prov);
            }
            if let Some(cap) = meta.capture_date {
                parts.push(format!("captured {cap}"));
            }
            if let Some(res_m) = meta.resolution_m {
                parts.push(format!("{res_m:.2}m"));
            }
            if let Some(acc_m) = meta.accuracy_m {
                parts.push(format!("acc {acc_m:.1}m"));
            }
            if parts.is_empty() {
                format!("Esri World Imagery Wayback ({})", release.item_title)
            } else {
                parts.join(" | ")
            }
        } else {
            format!("Esri World Imagery Wayback ({})", release.item_title)
        };

        Ok(TileIdentifyReport {
            source: "wayback".to_owned(),
            lon,
            lat,
            requested_zoom: z,
            effective_zoom,
            target_date: target_date.map(PackedDate::to_iso),
            match_policy,
            found: true,
            target_tile_id: tile_id.clone(),
            got_tile_id: Some(tile_id),
            got_level: Some(effective_zoom),
            is_fallback_zoom: effective_zoom < z,
            fallback_depth: z.saturating_sub(effective_zoom),
            is_default_layer: false,
            actual_date: Some(release.release_date.to_iso()),
            date_diff_days,
            epoch: None,
            provider_id: None,
            copyright: Some(copyright),
            release_num: Some(release.release_num),
            item_title: Some(release.item_title),
            tile_bounds: tile.wgs84_bounds(),
            available_dates: available_dates.into_iter().collect(),
            qp_requests_http: 0,
            qp_cache_hits: 0,
        })
    }

    /// Renders a centered `size × size` Web Mercator patch around `(lon, lat)` at zoom `z`
    /// from native `EPSG:3857` Wayback tiles (1:1 pixel copy, zero reprojection).
    #[allow(clippy::too_many_arguments)]
    pub async fn render_point_patch(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
        size: u32,
        release_num: Option<u32>,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        output_format: XyzOutputFormat,
        jpeg_quality: u8,
    ) -> Result<EncodedXyzTile> {
        if size == 0 || size > 1024 {
            return Err(GehiError::invalid_input(format!(
                "Patch size {size} out of supported range 1..=1024"
            )));
        }
        let effective_zoom = z.min(WAYBACK_MAX_ZOOM);
        let release = self
            .resolve_release_spec(release_num, target_date, match_policy, max_date_diff_days)
            .await?;

        let lat_c = lat.clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
        let (mx, my) = lon_lat_to_epsg3857(lon, lat_c);
        let world_px = (1u64 << effective_zoom) as f64 * TILE_SIZE as f64;
        let gx_center =
            ((mx + WEB_MERCATOR_HALF_WORLD) / WEB_MERCATOR_WORLD_SPAN * world_px).round() as i64;
        let gy_center =
            ((WEB_MERCATOR_HALF_WORLD - my) / WEB_MERCATOR_WORLD_SPAN * world_px).round() as i64;

        let half = i64::from(size) / 2;
        let max_px = world_px as i64;
        let px0 = (gx_center - half).clamp(0, max_px.saturating_sub(1));
        let py0 = (gy_center - half).clamp(0, max_px.saturating_sub(1));
        let px1 = (px0 + i64::from(size)).min(max_px);
        let py1 = (py0 + i64::from(size)).min(max_px);

        let limit = (1u64 << effective_zoom) as u32;
        let tx0 = (px0 / TILE_SIZE as i64).clamp(0, i64::from(limit - 1)) as u32;
        let tx1 = ((px1 - 1).max(px0) / TILE_SIZE as i64).clamp(0, i64::from(limit - 1)) as u32;
        let ty0 = (py0 / TILE_SIZE as i64).clamp(0, i64::from(limit - 1)) as u32;
        let ty1 = ((py1 - 1).max(py0) / TILE_SIZE as i64).clamp(0, i64::from(limit - 1)) as u32;

        let mut needed = Vec::new();
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                needed.push(WaybackTile::new(effective_zoom, tx, ty)?);
            }
        }
        let fetched = self.fetch_tiles_concurrent(&release, &needed, true).await?;
        let source_tiles = fetched.len();
        let quality = jpeg_quality.clamp(40, 100);

        let (bytes, content_type, has_transparency) =
            tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str, bool)> {
                let s = size as usize;
                let mut rgb = vec![0u8; s * s * 3];
                let mut alpha = vec![0u8; s * s];

                for (tile, jpeg) in fetched {
                    let decoded = validate_and_decode_jpeg(&jpeg)?;
                    let tile_gx0 = i64::from(tile.x) * TILE_SIZE as i64;
                    let tile_gy0 = i64::from(tile.y) * TILE_SIZE as i64;

                    let ov_x0 = tile_gx0.max(px0);
                    let ov_x1 = (tile_gx0 + TILE_SIZE as i64).min(px0 + i64::from(size));
                    let ov_y0 = tile_gy0.max(py0);
                    let ov_y1 = (tile_gy0 + TILE_SIZE as i64).min(py0 + i64::from(size));
                    if ov_x0 >= ov_x1 || ov_y0 >= ov_y1 {
                        continue;
                    }

                    let copy_w = (ov_x1 - ov_x0) as usize;
                    for gy in ov_y0..ov_y1 {
                        let sy = (gy - tile_gy0) as usize;
                        let dy = (gy - py0) as usize;
                        let sx0 = (ov_x0 - tile_gx0) as usize;
                        let dx0 = (ov_x0 - px0) as usize;

                        let src_off = (sy * TILE_SIZE + sx0) * 3;
                        let dst_off = (dy * s + dx0) * 3;
                        rgb[dst_off..dst_off + copy_w * 3]
                            .copy_from_slice(&decoded.as_slice()[src_off..src_off + copy_w * 3]);
                        alpha[dy * s + dx0..dy * s + dx0 + copy_w].fill(255);
                    }
                }

                let has_holes = alpha.contains(&0);
                let pixels = RenderedXyzPixels {
                    width: size,
                    height: size,
                    rgb,
                    alpha: if has_holes { Some(alpha) } else { None },
                };
                encode_rendered_pixels(&pixels, output_format, quality)
            })
            .await
            .map_err(|e| GehiError::io(format!("Wayback patch render failed: {e}")))??;

        Ok(EncodedXyzTile {
            z: effective_zoom,
            x: 0,
            y: 0,
            width: size,
            height: size,
            bytes,
            content_type,
            has_transparency,
            source_tiles,
            actual_dates: vec![release.release_date.to_iso()],
            min_got_level: Some(effective_zoom),
            max_got_level: Some(effective_zoom),
            used_default_layer: false,
        })
    }

    /// Inspects per-tile metadata across a viewport AOI for Wayback QA overlay display.
    #[allow(clippy::too_many_arguments)]
    pub async fn inspect_viewport_tiles(
        &self,
        aoi: &Aoi,
        z: u8,
        release_num: Option<u32>,
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        max_tiles: Option<usize>,
    ) -> Result<ViewportQaGrid> {
        let effective_zoom = z.min(WAYBACK_MAX_ZOOM);
        let release = self
            .resolve_release_spec(release_num, target_date, match_policy, max_date_diff_days)
            .await?;
        let tiles = aoi_to_xyz_tiles(aoi, effective_zoom)?;
        let limit = max_tiles.unwrap_or(2048);
        if tiles.len() > limit {
            return Err(GehiError::budget_exceeded(format!(
                "Wayback QA grid at zoom {effective_zoom} requires {} tiles, exceeding max_tiles ({limit})",
                tiles.len()
            )));
        }

        let date_iso = release.release_date.to_iso();
        let diff_days = target_date.map(|td| signed_days_diff(release.release_date, td));
        let is_fallback = effective_zoom < z;
        let fallback_depth = z.saturating_sub(effective_zoom);
        let copyright = format!("Esri World Imagery Wayback ({})", release.item_title);

        let mut features = Vec::with_capacity(tiles.len());
        for tile in &tiles {
            let tb = tile.wgs84_bounds();
            let path = format!("{}/{}/{}", tile.z, tile.x, tile.y);
            features.push(serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[
                        [tb.west, tb.south],
                        [tb.east, tb.south],
                        [tb.east, tb.north],
                        [tb.west, tb.north],
                        [tb.west, tb.south]
                    ]]
                },
                "properties": {
                    "found": true,
                    "tile_path": path,
                    "got_tile_path": path,
                    "target_level": z,
                    "got_level": effective_zoom,
                    "is_fallback": is_fallback,
                    "fallback_depth": fallback_depth,
                    "is_default_layer": false,
                    "actual_date": date_iso,
                    "date_diff_days": diff_days,
                    "release_num": release.release_num,
                    "item_title": release.item_title,
                    "copyright": copyright
                }
            }));
        }

        let total_tiles = tiles.len();
        Ok(ViewportQaGrid {
            source: "wayback".to_owned(),
            requested_zoom: z,
            effective_zoom,
            target_date: target_date.map(PackedDate::to_iso),
            match_policy,
            total_tiles,
            resolved_tiles: total_tiles,
            fallback_tiles: if is_fallback { total_tiles } else { 0 },
            default_layer_tiles: 0,
            missing_tiles: 0,
            unique_dates: vec![date_iso],
            geojson: serde_json::json!({
                "type": "FeatureCollection",
                "features": features
            }),
        })
    }

    /// Compact struct-based wrapper around [`Self::fetch_xyz_tile_sized`].
    pub async fn fetch_xyz_tile_with_query(
        &self,
        query: &WaybackTileQuery,
        tile: super::WaybackTile,
        tile_size: u32,
        output_format: XyzOutputFormat,
        jpeg_quality: u8,
    ) -> Result<EncodedXyzTile> {
        self.fetch_xyz_tile_sized(
            query.release_num,
            query.target_date,
            query.match_policy,
            query.max_date_diff_days,
            tile.z,
            tile.x,
            tile.y,
            tile_size,
            output_format,
            jpeg_quality,
        )
        .await
    }

    /// Compact struct-based wrapper around [`Self::identify_point_tile`].
    pub async fn identify_point_with_query(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
        query: &WaybackTileQuery,
    ) -> Result<TileIdentifyReport> {
        self.identify_point_tile(
            lon,
            lat,
            z,
            query.release_num,
            query.target_date,
            query.match_policy,
            query.max_date_diff_days,
        )
        .await
    }

    /// Compact struct-based wrapper around [`Self::render_point_patch`].
    pub async fn render_point_patch_with_query(
        &self,
        lon_lat: (f64, f64),
        z: u8,
        size: u32,
        query: &WaybackTileQuery,
        output_format: XyzOutputFormat,
        jpeg_quality: u8,
    ) -> Result<EncodedXyzTile> {
        self.render_point_patch(
            lon_lat.0,
            lon_lat.1,
            z,
            size,
            query.release_num,
            query.target_date,
            query.match_policy,
            query.max_date_diff_days,
            output_format,
            jpeg_quality,
        )
        .await
    }

    /// Compact struct-based wrapper around [`Self::inspect_viewport_tiles`].
    pub async fn inspect_viewport_with_query(
        &self,
        aoi: &Aoi,
        z: u8,
        query: &WaybackTileQuery,
        max_tiles: Option<usize>,
    ) -> Result<ViewportQaGrid> {
        self.inspect_viewport_tiles(
            aoi,
            z,
            query.release_num,
            query.target_date,
            query.match_policy,
            query.max_date_diff_days,
            max_tiles,
        )
        .await
    }
}
