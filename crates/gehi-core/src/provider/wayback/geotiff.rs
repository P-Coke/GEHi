use super::grid::{
    WaybackPreviewAccumulator, WebMercatorGridSpec, validate_wayback_geotiff_args,
    validate_wayback_outputs_overwrite,
};
use super::writer::{
    PassthroughWriterState, finalize_wayback_tiff, init_wayback_passthrough_writer,
    init_wayback_tiff_writer, write_wayback_stripe,
};
use super::{
    WaybackClient, WaybackDownloadOptions, WaybackDownloadReport, WaybackRelease, WaybackTile,
    aoi_to_xyz_tiles,
};
use crate::error::{GehiError, Result};
use crate::fs_util::write_json_atomic;
use crate::raster::{
    Compression, RgbTile, TILE_SIZE, inspect_geotiff_metadata, inspect_jpeg_header,
    reproject_with_gdalwarp, validate_and_decode_jpeg, validate_jpeg_bytes,
    write_preview_png_with_overwrite, write_world_file_from_geotransform,
};
use crate::tile::Aoi;
use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use tiff_core::{ByteOrder, Predictor};
use tiff_writer::JpegOptions;
use tiff_writer::compress::{BlockEncodingOptions, compress_block};
use tokio::task::JoinSet;

/// Deduplicated cross-task map of prefetched Wayback JPEG tiles keyed by `(release_num, tile)`.
pub type WaybackPrefetchMap = HashMap<(u32, WaybackTile), Arc<Vec<u8>>>;

impl WaybackClient {
    /// Concurrently fetches AOI tiles for `release` at zoom `z` and streams them **row-stripe by
    /// row-stripe** (`O(width)` RAM) into a native `EPSG:3857` tiled GeoTIFF.
    ///
    /// Preserves legacy signature with `jpeg_passthrough = false` so explicit `compression` is
    /// always honored verbatim. For `jpeg-passthrough`, sidecars, and `--crs` reprojection, use
    /// [`Self::download_geotiff_with_options`].
    #[allow(clippy::too_many_arguments)]
    pub async fn download_geotiff(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_path: impl AsRef<Path>,
        compression: Compression,
        alpha: bool,
        clip_aoi: bool,
        overwrite: bool,
    ) -> Result<WaybackDownloadReport> {
        let opts = WaybackDownloadOptions {
            compression,
            jpeg_passthrough: false,
            alpha,
            clip_aoi,
            overwrite,
            ..WaybackDownloadOptions::default()
        };
        self.download_geotiff_with_options(aoi, z, release, out_path, &opts)
            .await
    }

    /// Full-featured Wayback GeoTIFF download supporting native `EPSG:3857` 256×256
    /// **`jpeg-passthrough`** zero-decode/zero-reencode mode (with automatic fallback to
    /// `opts.compression` when pixel-modifying options are active), `.tfw` world file,
    /// `preview_png`, `provenance.json`, and optional `--crs` reprojection via `gdalwarp`.
    pub async fn download_geotiff_with_options(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_path: impl AsRef<Path>,
        opts: &WaybackDownloadOptions,
    ) -> Result<WaybackDownloadReport> {
        self.download_geotiff_with_prefetched(aoi, z, release, out_path, opts, None)
            .await
    }

    /// Like [`Self::download_geotiff_with_options`], optionally reading tiles from a pre-fetched
    /// cross-task deduplicated map (`(release_num, WaybackTile) -> raw JPEG bytes`) before falling
    /// back to network/cache fetches.
    pub async fn download_geotiff_with_prefetched(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_path: impl AsRef<Path>,
        opts: &WaybackDownloadOptions,
        prefetched: Option<&WaybackPrefetchMap>,
    ) -> Result<WaybackDownloadReport> {
        let out_path = out_path.as_ref().to_path_buf();
        let target_crs_trimmed = opts
            .target_crs
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("EPSG:3857"));
        let use_jpeg_passthrough = opts.jpeg_passthrough
            && !opts.alpha
            && !opts.clip_aoi
            && opts.preview_png.is_none()
            && target_crs_trimmed.is_none();

        validate_wayback_outputs_overwrite(&out_path, opts)?;
        if !use_jpeg_passthrough {
            validate_wayback_geotiff_args(&out_path, opts.compression, opts.alpha, opts.overwrite)?;
        }

        let xyz_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if xyz_tiles.is_empty() {
            return Err(GehiError::no_data(format!(
                "AOI produced zero Wayback tiles at zoom {z}"
            )));
        }

        let mut report = if use_jpeg_passthrough {
            self.download_geotiff_jpeg_passthrough(aoi, z, release, &out_path, opts, prefetched)
                .await?
        } else {
            self.download_geotiff_decoded_streaming(
                aoi, z, release, &xyz_tiles, &out_path, opts, prefetched,
            )
            .await?
        };

        // Optional reprojection via external gdalwarp in spawn_blocking.
        if let Some(target_crs) = target_crs_trimmed {
            let out_owned = report.path.clone();
            let crs_owned = target_crs.to_owned();
            let gdalwarp_owned = opts.gdalwarp_bin.clone();
            let want_world = opts.world_file;
            let (meta, regen_tfw) = tokio::task::spawn_blocking(move || {
                reproject_with_gdalwarp(
                    &out_owned,
                    &out_owned,
                    &crs_owned,
                    gdalwarp_owned.as_deref(),
                )?;
                let meta = inspect_geotiff_metadata(&out_owned, gdalwarp_owned.as_deref())?;
                let tfw = if want_world {
                    Some(write_world_file_from_geotransform(
                        &out_owned,
                        &meta.geotransform,
                        true,
                    )?)
                } else {
                    None
                };
                Ok::<_, GehiError>((meta, tfw))
            })
            .await
            .map_err(|e| GehiError::io(format!("Wayback gdalwarp task join failure: {e}")))??;

            report.crs = target_crs.to_owned();
            report.width = meta.width;
            report.height = meta.height;
            report.geotransform = meta.geotransform;
            report.effective_compression = "deflate".to_owned();
            report.grid_snapped_to_tiles = false;
            if let Some(tfw) = regen_tfw {
                report.world_file_path = Some(tfw);
            }
            report.bytes_written = std::fs::metadata(&report.path)
                .map(|m| m.len())
                .unwrap_or(report.bytes_written);
        }

        // Optional provenance sidecar JSON.
        if opts.write_provenance || opts.provenance_path.is_some() {
            let prov_dest = opts
                .provenance_path
                .clone()
                .unwrap_or_else(|| report.path.with_extension("provenance.json"));
            let prov = serde_json::json!({
                "tool": "gehi",
                "version": env!("CARGO_PKG_VERSION"),
                "created_at_utc": Utc::now().to_rfc3339(),
                "source": "esri_wayback",
                "release_num": report.release_num,
                "release_date": report.release_date.to_iso(),
                "item_title": report.item_title,
                "zoom": report.zoom,
                "crs": report.crs,
                "width": report.width,
                "height": report.height,
                "bands": report.bands,
                "geotransform": report.geotransform,
                "tiles_written": report.tiles_written,
                "bytes_written": report.bytes_written,
                "effective_compression": report.effective_compression,
                "grid_snapped_to_tiles": report.grid_snapped_to_tiles,
            });
            write_json_atomic(&prov_dest, &prov, opts.overwrite)?;
            report.provenance_path = Some(prov_dest);
        }

        Ok(report)
    }

    async fn download_geotiff_jpeg_passthrough(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        out_path: &Path,
        opts: &WaybackDownloadOptions,
        prefetched: Option<&WaybackPrefetchMap>,
    ) -> Result<WaybackDownloadReport> {
        let grid = WebMercatorGridSpec::from_bbox_snapped_to_tiles(&aoi.bounds(), z)?;
        let tile_x0 = (grid.raster_x0 / TILE_SIZE as i64) as u32;
        let tile_y0 = (grid.raster_y0 / TILE_SIZE as i64) as u32;
        let tiles_across = grid.tiles_across();
        let tiles_down = grid.tiles_down();

        let mut writer_state: Option<PassthroughWriterState> = None;
        let mut tiles_written = 0usize;

        // Continuous cross-row sliding-window pipeline: saturates full AIMD/BBR concurrency
        // across row boundaries with zero row-end tail stalls while keeping RAM O(width + inflight).
        let max_inflight = self.max_download_concurrency();
        let max_lookahead_rows = ((max_inflight.saturating_mul(2)) / tiles_across.max(1))
            .max(2)
            .min(tiles_down.max(1));

        let mut pending_queue: VecDeque<(usize, usize, WaybackTile)> = VecDeque::new();
        let mut queued_rows = 0usize;
        let mut next_write_row = 0usize;
        let mut ready_rows: HashMap<usize, Vec<Option<Vec<u8>>>> = HashMap::new();
        let mut row_remaining: HashMap<usize, usize> = HashMap::new();
        let mut join_set: JoinSet<(usize, usize, WaybackTile, Result<Vec<u8>>)> = JoinSet::new();

        while next_write_row < tiles_down {
            // Enqueue future rows up to bounded lookahead budget.
            while queued_rows < tiles_down && (queued_rows - next_write_row) < max_lookahead_rows {
                let ty = queued_rows;
                queued_rows += 1;
                let y = tile_y0 + (ty as u32);
                let mut slots: Vec<Option<Vec<u8>>> = vec![None; tiles_across];
                let mut missing = 0usize;
                for (tx, slot) in slots.iter_mut().enumerate() {
                    let tile = WaybackTile {
                        z,
                        x: tile_x0 + (tx as u32),
                        y,
                    };
                    if let Some(b) = prefetched.and_then(|m| m.get(&(release.release_num, tile))) {
                        *slot = Some((**b).clone());
                    } else {
                        missing += 1;
                        pending_queue.push_back((ty, tx, tile));
                    }
                }
                ready_rows.insert(ty, slots);
                row_remaining.insert(ty, missing);
            }

            // Fill all available network concurrency slots across lookahead rows.
            while join_set.len() < max_inflight {
                let Some((ty, tx, tile)) = pending_queue.pop_front() else {
                    break;
                };
                let client = self.clone();
                let rel = release.clone();
                join_set.spawn(async move {
                    let res = client.fetch_tile_jpeg(&rel, tile).await;
                    (ty, tx, tile, res)
                });
            }

            // Drain any completed rows in strict top-to-bottom GeoTIFF block order.
            while next_write_row < tiles_down
                && row_remaining.get(&next_write_row).copied().unwrap_or(1) == 0
            {
                let ty = next_write_row;
                next_write_row += 1;
                row_remaining.remove(&ty);
                let row_slots = ready_rows.remove(&ty).unwrap_or_default();
                let y = tile_y0 + (ty as u32);
                for (tx, raw_opt) in row_slots.into_iter().enumerate() {
                    let tile = WaybackTile {
                        z,
                        x: tile_x0 + (tx as u32),
                        y,
                    };
                    let raw = raw_opt.ok_or_else(|| {
                        GehiError::no_data(format!(
                            "Missing Wayback tile ({}/{}/{}) during passthrough export",
                            tile.z, tile.x, tile.y
                        ))
                    })?;
                    let trimmed = validate_jpeg_bytes(&raw)?;
                    let hdr = inspect_jpeg_header(trimmed)?;
                    if usize::from(hdr.width) != TILE_SIZE || usize::from(hdr.height) != TILE_SIZE {
                        return Err(GehiError::protocol(format!(
                            "Wayback tile ({}/{}/{}) has dimensions {}x{}, expected {TILE_SIZE}x{TILE_SIZE}",
                            tile.z, tile.x, tile.y, hdr.width, hdr.height
                        )));
                    }

                    if writer_state.is_none() {
                        let (w, h) =
                            init_wayback_passthrough_writer(out_path, &grid, opts.bigtiff, hdr)?;
                        writer_state = Some(PassthroughWriterState {
                            writer: w,
                            handle: h,
                            expected_subsampling: hdr.ycbcr_subsampling,
                            expected_is_rgb: hdr.is_rgb,
                        });
                    }

                    let state = writer_state.as_mut().expect("writer initialized");
                    let block_index = ty * tiles_across + tx;
                    let compatible = hdr.components == 3
                        && hdr.is_rgb == state.expected_is_rgb
                        && (hdr.is_rgb || hdr.ycbcr_subsampling == state.expected_subsampling);

                    if compatible {
                        state
                            .writer
                            .write_block_raw(&state.handle, block_index, trimmed)
                            .map_err(|e| {
                                GehiError::io(format!(
                                    "Failed to write Wayback raw JPEG block {block_index}: {e}"
                                ))
                            })?;
                    } else {
                        let rgb = validate_and_decode_jpeg(trimmed)?;
                        let jpeg_opts = JpegOptions { quality: 90 };
                        let transcoded = compress_block(
                            &rgb.data,
                            BlockEncodingOptions {
                                byte_order: ByteOrder::LittleEndian,
                                compression: tiff_core::Compression::Jpeg,
                                predictor: Predictor::None,
                                samples_per_pixel: 3,
                                row_width_pixels: TILE_SIZE,
                                jpeg_options: Some(&jpeg_opts),
                                jpeg_sampling: Some(state.expected_subsampling),
                                deflate_level: None,
                            },
                            0,
                        )
                        .map_err(|e| {
                            GehiError::io(format!(
                                "Failed to transcode mismatched Wayback JPEG tile ({}/{}/{}): {e}",
                                tile.z, tile.x, tile.y
                            ))
                        })?;
                        state
                            .writer
                            .write_block_raw(&state.handle, block_index, &transcoded)
                            .map_err(|e| {
                                GehiError::io(format!(
                                    "Failed to write transcoded Wayback JPEG block {block_index}: {e}"
                                ))
                            })?;
                    }
                    tiles_written += 1;
                }
            }

            if next_write_row >= tiles_down {
                break;
            }

            if let Some(joined) = join_set.join_next().await {
                let (ty, tx, _tile, res) = joined.map_err(|e| {
                    GehiError::io(format!("Wayback passthrough fetch task panicked: {e}"))
                })?;
                let bytes = match res {
                    Ok(b) => b,
                    Err(err) => {
                        join_set.abort_all();
                        return Err(err);
                    }
                };
                if let Some(slots) = ready_rows.get_mut(&ty) {
                    slots[tx] = Some(bytes);
                }
                if let Some(rem) = row_remaining.get_mut(&ty) {
                    *rem = rem.saturating_sub(1);
                }
            } else if pending_queue.is_empty() && queued_rows >= tiles_down {
                break;
            }
        }

        let state = writer_state
            .ok_or_else(|| GehiError::no_data("Wayback passthrough export produced zero tiles"))?;
        let mut report = finalize_wayback_tiff(
            state.writer,
            out_path.to_path_buf(),
            opts.overwrite,
            release,
            z,
            &grid,
            3,
            tiles_written,
            "jpeg_passthrough".to_owned(),
            true,
        )?;
        if opts.world_file {
            report.world_file_path = Some(write_world_file_from_geotransform(
                &report.path,
                &report.geotransform,
                opts.overwrite,
            )?);
        }
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_geotiff_decoded_streaming(
        &self,
        aoi: &Aoi,
        z: u8,
        release: &WaybackRelease,
        xyz_tiles: &[WaybackTile],
        out_path: &Path,
        opts: &WaybackDownloadOptions,
        prefetched: Option<&WaybackPrefetchMap>,
    ) -> Result<WaybackDownloadReport> {
        let grid = WebMercatorGridSpec::from_bbox(&aoi.bounds(), z)?;
        let bands: usize = if opts.alpha { 4 } else { 3 };
        let tiles_down = grid.tiles_down();

        // Schedule each tile to enter on its first overlapping stripe and evict after its last.
        let mut stripe_enters: Vec<Vec<WaybackTile>> = vec![Vec::new(); tiles_down];
        let mut tile_last_stripe: HashMap<WaybackTile, usize> =
            HashMap::with_capacity(xyz_tiles.len());
        for &tile in xyz_tiles {
            let tile_y0 = i64::from(tile.y) * (TILE_SIZE as i64);
            let tile_y1 = tile_y0 + (TILE_SIZE as i64);
            let oy0 = tile_y0.max(grid.raster_y0);
            let oy1 = tile_y1.min(grid.raster_y0 + i64::from(grid.height));
            if oy0 >= oy1 {
                continue;
            }
            let first_stripe = ((oy0 - grid.raster_y0) / (TILE_SIZE as i64)) as usize;
            let last_stripe = (((oy1 - 1) - grid.raster_y0) / (TILE_SIZE as i64)) as usize;
            if first_stripe < tiles_down {
                stripe_enters[first_stripe].push(tile);
                tile_last_stripe.insert(tile, last_stripe.min(tiles_down - 1));
            }
        }

        let (mut writer, handle) = init_wayback_tiff_writer(
            out_path,
            &grid,
            opts.compression,
            opts.alpha,
            bands,
            opts.bigtiff,
        )?;
        let mut preview_acc = match opts.preview_png.as_ref() {
            Some(_) => Some(WaybackPreviewAccumulator::new(
                grid.width,
                grid.height,
                bands,
                opts.preview_max_edge.max(1),
                opts.max_raster_bytes,
            )?),
            None => None,
        };
        let mut stripe_buf = Vec::new();
        let mut block_buf = vec![0u8; TILE_SIZE * TILE_SIZE * bands];
        let mut active_tiles: HashMap<WaybackTile, RgbTile> = HashMap::new();
        let mut tiles_written = 0usize;

        // Continuous cross-stripe sliding-window fetch + parallel JPEG decode overlapped with I/O.
        let max_inflight = self.max_download_concurrency();
        let avg_stripe_tiles = (xyz_tiles.len() / tiles_down.max(1)).max(1);
        let max_lookahead_stripes = ((max_inflight.saturating_mul(2)) / avg_stripe_tiles)
            .max(2)
            .min(tiles_down.max(1));

        let mut pending_queue: VecDeque<(usize, WaybackTile)> = VecDeque::new();
        let mut queued_stripes = 0usize;
        let mut next_write_stripe = 0usize;
        let mut stripe_remaining: Vec<usize> = vec![0; tiles_down];
        let mut buffered_decoded: HashMap<usize, Vec<(WaybackTile, RgbTile)>> = HashMap::new();
        let mut join_set: JoinSet<(usize, WaybackTile, Result<RgbTile>)> = JoinSet::new();

        while next_write_stripe < tiles_down {
            while queued_stripes < tiles_down
                && (queued_stripes - next_write_stripe) < max_lookahead_stripes
            {
                let sr = queued_stripes;
                queued_stripes += 1;
                let entering = std::mem::take(&mut stripe_enters[sr]);
                let mut missing = 0usize;
                let mut ready_for_sr = Vec::new();
                for tile in entering {
                    if let Some(raw) = prefetched.and_then(|m| m.get(&(release.release_num, tile)))
                    {
                        let rgb = validate_and_decode_jpeg(raw)?;
                        ready_for_sr.push((tile, rgb));
                    } else {
                        missing += 1;
                        pending_queue.push_back((sr, tile));
                    }
                }
                stripe_remaining[sr] = missing;
                if !ready_for_sr.is_empty() {
                    buffered_decoded.insert(sr, ready_for_sr);
                }
            }

            while join_set.len() < max_inflight {
                let Some((sr, tile)) = pending_queue.pop_front() else {
                    break;
                };
                let client = self.clone();
                let rel = release.clone();
                join_set.spawn(async move {
                    let res = match client.fetch_tile_jpeg(&rel, tile).await {
                        Ok(jpeg) => {
                            tokio::task::spawn_blocking(move || validate_and_decode_jpeg(&jpeg))
                                .await
                                .map_err(|e| {
                                    GehiError::io(format!("Wayback JPEG decode join failed: {e}"))
                                })
                                .and_then(|r| r)
                        }
                        Err(e) => Err(e),
                    };
                    (sr, tile, res)
                });
            }

            while next_write_stripe < tiles_down && stripe_remaining[next_write_stripe] == 0 {
                let stripe_row = next_write_stripe;
                next_write_stripe += 1;
                if let Some(decoded_list) = buffered_decoded.remove(&stripe_row) {
                    for (tile, rgb) in decoded_list {
                        active_tiles.insert(tile, rgb);
                        tiles_written += 1;
                    }
                }

                let stripe_tiles: Vec<(&WaybackTile, &RgbTile)> = active_tiles.iter().collect();
                let stripe_h = write_wayback_stripe(
                    &mut writer,
                    &handle,
                    &grid,
                    aoi,
                    stripe_row,
                    bands,
                    opts.clip_aoi,
                    &stripe_tiles,
                    &mut stripe_buf,
                    &mut block_buf,
                )?;

                if let Some(ref mut acc) = preview_acc {
                    acc.ingest_stripe(stripe_row * TILE_SIZE, stripe_h, &stripe_buf);
                }

                active_tiles.retain(|tile, _| {
                    tile_last_stripe
                        .get(tile)
                        .copied()
                        .is_some_and(|last| last > stripe_row)
                });
            }

            if next_write_stripe >= tiles_down {
                break;
            }

            if let Some(joined) = join_set.join_next().await {
                let (sr, tile, res) = joined.map_err(|e| {
                    GehiError::io(format!("Wayback streaming decode task panicked: {e}"))
                })?;
                let rgb = match res {
                    Ok(r) => r,
                    Err(err) => {
                        join_set.abort_all();
                        return Err(err);
                    }
                };
                buffered_decoded.entry(sr).or_default().push((tile, rgb));
                stripe_remaining[sr] = stripe_remaining[sr].saturating_sub(1);
            } else if pending_queue.is_empty() && queued_stripes >= tiles_down {
                break;
            }
        }

        let mut report = finalize_wayback_tiff(
            writer,
            out_path.to_path_buf(),
            opts.overwrite,
            release,
            z,
            &grid,
            bands,
            tiles_written,
            opts.compression.as_str().to_owned(),
            false,
        )?;

        if opts.world_file {
            report.world_file_path = Some(write_world_file_from_geotransform(
                &report.path,
                &report.geotransform,
                opts.overwrite,
            )?);
        }

        if let (Some(preview_path), Some(acc)) = (opts.preview_png.as_ref(), preview_acc) {
            let preview_owned = preview_path.clone();
            let max_edge = opts.preview_max_edge.max(1);
            let overwrite = opts.overwrite;
            tokio::task::spawn_blocking(move || {
                write_preview_png_with_overwrite(
                    &preview_owned,
                    &acc.data,
                    acc.width,
                    acc.height,
                    acc.bands,
                    max_edge,
                    overwrite,
                )
            })
            .await
            .map_err(|e| GehiError::io(format!("Wayback preview PNG task join failure: {e}")))??;
            report.preview_png_path = Some(preview_path.clone());
        }

        Ok(report)
    }
}
