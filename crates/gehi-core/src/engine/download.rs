//! Streaming GeoTIFF download, in-memory raster buffer compositing, and XYZ slippy tile rendering.

use crate::engine::GehiEngine;
use crate::engine::config::{DateMatchPolicy, DownloadOptions, ResolveOptions};
use crate::engine::preview::PreviewAccumulator;
use crate::engine::resolve::{
    DecodedRgb, FetchedSourcePayloadEx, TileDecodeMode, check_cancelled, fetch_candidate_chain_ex,
    is_cancelled, source_fetch_key, validate_fallback_levels,
};
use crate::engine::types::{
    DownloadReport, JobTelemetry, ProgressCallback, ProgressEvent, ProgressPhase, ProvenanceReport,
    RasterBuffer, RenderedXyzTile,
};
use crate::error::{GehiError, Result};
use crate::proto::DatedTileRecord;
use crate::raster::{
    DEFAULT_TILE_POOL_CAPACITY, GeoTiffWriterOptions, JpegPassthroughOptions, RasterGridSpec,
    ResampleMode, RgbTile, StreamingGeoTiffWriter, TILE_SIZE, TileBufferPool,
    crop_and_upscale_parent, encode_rgba_png, inspect_geotiff_metadata, inspect_jpeg_header,
    render_xyz_rgba, reproject_with_gdalwarp, validate_and_decode_jpeg,
    write_preview_png_with_overwrite, write_world_file_from_geotransform, xyz_tile_bounds,
};
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use chrono::Utc;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tempfile::NamedTempFile;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::JoinSet;

const LOOKAHEAD_STRIPES: usize = 6;
const MAX_LOOKAHEAD_STRIPES_NARROW: usize = 32;
const DECODED_TILE_BYTES: usize = TILE_SIZE * TILE_SIZE * 3;
const MAX_LOOKAHEAD_DECODED_RAM_BYTES: usize = 256 * 1024 * 1024;
const WRITER_CHANNEL_CAPACITY: usize = 4;

impl GehiEngine {
    /// Downloads historical imagery for `aoi` at `zoom` and streams it **row-stripe by row-stripe**
    /// (`O(width)` RAM) into an atomically finalized GeoTIFF at `out_path`.
    pub async fn download_geotiff(
        &self,
        aoi: &Aoi,
        zoom: u8,
        out_path: &Path,
        opts: &DownloadOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<DownloadReport> {
        let started = Instant::now();
        let res = self
            .download_geotiff_inner(
                aoi,
                zoom,
                out_path,
                opts,
                cancel.as_ref(),
                progress.as_ref(),
                started,
            )
            .await;

        // Persist BBR warm-start state and flush pending SQLite WAL writes cleanly on completion, error, or cancellation.
        self.egress.persist_bbr_state(&self.cache);
        let flush_res = self.cache.flush().await;
        match (res, flush_res) {
            (Ok(report), Ok(())) => Ok(report),
            (Err(err), _) => Err(err),
            (Ok(_), Err(flush_err)) => Err(flush_err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_geotiff_inner(
        &self,
        aoi: &Aoi,
        zoom: u8,
        out_path: &Path,
        opts: &DownloadOptions,
        cancel: Option<&Arc<AtomicBool>>,
        progress: Option<&ProgressCallback>,
        started: Instant,
    ) -> Result<DownloadReport> {
        check_cancelled(cancel)?;
        validate_fallback_levels(opts.fallback_levels)?;

        // Overwrite safety pre-check across ALL outputs BEFORE any network or disk I/O.
        check_download_outputs_overwrite(out_path, opts)?;

        // Enforce tile budget guardrail BEFORE fetching any packets or imagery.
        let tiles =
            self.enumerate_tiles_with_budget(aoi, zoom, opts.max_tiles, opts.force_no_limit)?;
        let mut use_jpeg_passthrough = opts.jpeg_passthrough
            && !opts.alpha
            && !opts.clip_to_aoi
            && opts.fallback_levels == 0
            && opts.preview_png.is_none()
            && opts.target_crs.is_none();
        let mut grid = if use_jpeg_passthrough {
            RasterGridSpec::from_bbox_snapped_to_tiles(&aoi.bounds(), zoom)?
        } else {
            RasterGridSpec::from_bbox(&aoi.bounds(), zoom)?
        };
        let max_raster_bytes = self.effective_max_raster_bytes(opts.max_raster_bytes);

        // Pre-warm DNS/TCP/TLS/HTTP2 connections in the background while dbRoot & qp packets load.
        if self.config.base_url_override.is_none() {
            self.egress.spawn_prewarm(vec![
                "https://kh.google.com/flatfile?f1-0-i.1".to_owned(),
                "https://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".to_owned(),
            ]);
        }

        emit_progress(
            progress,
            ProgressPhase::DbRoot,
            0,
            tiles.len(),
            0,
            0,
            0,
            "Loading dbRoot.v5",
        );
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel)?;

        emit_progress(
            progress,
            ProgressPhase::ResolvingPackets,
            0,
            tiles.len(),
            0,
            0,
            0,
            "Resolving quadtree packets",
        );
        let (plans, _tree) = self
            .resolve_tiles_from_list(
                &loaded.parsed,
                &tiles,
                opts.target_date,
                opts.match_policy,
                opts.max_date_diff_days,
                opts.fallback_levels,
                cancel,
                false,
            )
            .await?;
        check_cancelled(cancel)?;

        let total_tiles = plans.len();
        let resolved_tiles = plans.iter().filter(|p| p.record.is_some()).count();
        let fallback_zoom_tiles = plans
            .iter()
            .filter(|p| p.record.is_some() && p.is_fallback_zoom)
            .count();
        if use_jpeg_passthrough && fallback_zoom_tiles > 0 {
            use_jpeg_passthrough = false;
            grid = RasterGridSpec::from_bbox(&aoi.bounds(), zoom)?;
        }

        let mut unique_urls_set: HashSet<String> = HashSet::new();
        for p in &plans {
            if let Some(ref url) = p.url {
                unique_urls_set.insert(url.clone());
            }
        }
        let unique_urls = unique_urls_set.len();
        let dedup_saved = resolved_tiles.saturating_sub(unique_urls);

        // Index plans by Keyhole row for O(width * lookahead) pipelined stripe streaming.
        let mut plans_by_row: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for (idx, plan) in plans.iter().enumerate() {
            plans_by_row
                .entry(plan.target_tile.row)
                .or_default()
                .push(idx);
        }

        let (eager_writer, bands) = if use_jpeg_passthrough {
            (None, 3usize)
        } else {
            let writer_opts = GeoTiffWriterOptions {
                compression: opts.compression,
                alpha: opts.alpha,
                bigtiff: opts.bigtiff,
                world_file: opts.world_file,
            };
            let w = StreamingGeoTiffWriter::create(out_path, grid, writer_opts)?;
            let b = w.bands();
            (Some(w), b)
        };
        let clip_aoi = if opts.clip_to_aoi && matches!(aoi, Aoi::Geometry { .. }) {
            Some(aoi.clone())
        } else {
            None
        };

        // Optional O(preview_size) streaming preview accumulator with OOM protection.
        let preview_acc = match opts.preview_png.as_ref() {
            Some(_) => Some(PreviewAccumulator::new(
                grid,
                bands,
                opts.preview_max_edge,
                max_raster_bytes,
            )?),
            None => None,
        };

        // Pre-compute stripe-to-plan mappings and globally deduplicated unique sources across ALL
        // stripes so shared parent tiles and stripe-boundary rows are fetched strictly once.
        let stripes_total = grid.tiles_down();
        let mut stripe_plan_indices: Vec<Vec<usize>> = Vec::with_capacity(stripes_total);
        for stripe_row in 0..stripes_total {
            let mut indices = Vec::new();
            if let Some((row_min, row_max)) = grid.stripe_keyhole_row_range(stripe_row) {
                for row in row_min..=row_max {
                    if let Some(row_indices) = plans_by_row.get(&row) {
                        indices.extend_from_slice(row_indices);
                    }
                }
            }
            stripe_plan_indices.push(indices);
        }

        struct SourceSpec {
            got_path: String,
            candidates: Vec<DatedTileRecord>,
            remaining_stripes: usize,
            dependent_stripes: Vec<usize>,
        }

        let mut sources: Vec<SourceSpec> = Vec::new();
        let mut source_map: HashMap<String, usize> = HashMap::new();
        let mut plan_source_ids: Vec<Option<usize>> = vec![None; total_tiles];

        for (plan_idx, plan) in plans.iter().enumerate() {
            let Some(ref got_tile) = plan.got_tile else {
                continue;
            };
            if plan.candidates.is_empty() {
                continue;
            }
            let key = source_fetch_key(&got_tile.path, &plan.candidates);
            let sid = match source_map.entry(key) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let id = sources.len();
                    e.insert(id);
                    sources.push(SourceSpec {
                        got_path: got_tile.path.clone(),
                        candidates: plan.candidates.clone(),
                        remaining_stripes: 0,
                        dependent_stripes: Vec::new(),
                    });
                    id
                }
            };
            plan_source_ids[plan_idx] = Some(sid);
        }

        let mut stripe_unique_sources: Vec<Vec<usize>> = Vec::with_capacity(stripes_total);
        let mut stripe_pending: Vec<usize> = Vec::with_capacity(stripes_total);
        for (stripe_row, indices) in stripe_plan_indices.iter().enumerate() {
            let mut seen_in_stripe: HashSet<usize> = HashSet::new();
            let mut unique_sids: Vec<usize> = Vec::new();
            for &plan_idx in indices {
                if let Some(sid) = plan_source_ids[plan_idx]
                    && seen_in_stripe.insert(sid)
                {
                    unique_sids.push(sid);
                    sources[sid].remaining_stripes += 1;
                    sources[sid].dependent_stripes.push(stripe_row);
                }
            }
            stripe_pending.push(unique_sids.len());
            stripe_unique_sources.push(unique_sids);
        }

        // Dedicated OS writer thread overlapping GeoTIFF compositing, parallel Deflate/Zstd
        // compression (or zero-decode raw-JPEG pass-through), preview accumulation, and disk I/O
        // 100% with async tile networking.
        enum StripeTilePayload {
            Decoded(Vec<(KeyholeTile, KeyholeTile, Arc<DecodedRgb>)>),
            RawJpeg(Vec<(KeyholeTile, Arc<Vec<u8>>)>),
        }

        struct StripeWriteJob {
            stripe_row: usize,
            payload: StripeTilePayload,
            missing_tiles: usize,
            cached_hits: usize,
            bytes_downloaded: u64,
        }

        let (stripe_tx, mut stripe_rx) =
            tokio::sync::mpsc::channel::<StripeWriteJob>(WRITER_CHANNEL_CAPACITY);
        let writer_abort = Arc::new(AtomicBool::new(false));
        let writer_abort_t = Arc::clone(&writer_abort);
        let writer_clip_aoi = clip_aoi;
        let writer_progress = progress.cloned();
        let writer_resample = opts.resample_mode;
        let writer_overwrite = opts.overwrite;
        let writer_out_path = out_path.to_path_buf();
        let writer_bigtiff = opts.bigtiff;
        let writer_world_file = opts.world_file;

        let writer_handle = std::thread::Builder::new()
            .name("gehi-geotiff-writer".to_owned())
            .spawn(
                move || -> Result<(crate::raster::GeoTiffWriteReport, Option<PreviewAccumulator>)> {
                    let mut writer: Option<StreamingGeoTiffWriter> = eager_writer;
                    let mut preview_acc = preview_acc;

                    while let Some(job) = stripe_rx.blocking_recv() {
                        if writer_abort_t.load(Ordering::Acquire) {
                            return Err(GehiError::cancelled("GeoTIFF writer aborted"));
                        }

                        match job.payload {
                            StripeTilePayload::RawJpeg(raw_tiles) => {
                                if writer.is_none() {
                                    let mut pt_opts = JpegPassthroughOptions {
                                        bigtiff: writer_bigtiff,
                                        world_file: writer_world_file,
                                        ..JpegPassthroughOptions::default()
                                    };
                                    if let Some((_, first_jpeg)) = raw_tiles.first()
                                        && let Ok(hdr) = inspect_jpeg_header(first_jpeg)
                                        && hdr.components == 3
                                        && !hdr.is_rgb
                                    {
                                        pt_opts.ycbcr_subsampling = hdr.ycbcr_subsampling;
                                        pt_opts.is_rgb = false;
                                    }
                                    writer = Some(StreamingGeoTiffWriter::create_jpeg_passthrough(
                                        &writer_out_path,
                                        grid,
                                        pt_opts,
                                    )?);
                                }
                                let w = writer
                                    .as_mut()
                                    .expect("passthrough writer initialized above");
                                let raw_refs: Vec<(KeyholeTile, &[u8])> = raw_tiles
                                    .iter()
                                    .map(|(t, bytes)| (t.clone(), bytes.as_slice()))
                                    .collect();
                                w.write_raw_jpeg_tile_stripe(job.stripe_row, &raw_refs)
                                    .map_err(|e| {
                                        if e.hint.is_empty() {
                                            e.with_hint(
                                                "Retry with --compression jpeg or --compression deflate if source tiles have mixed JPEG subsampling or grayscale tiles.",
                                            )
                                        } else {
                                            e
                                        }
                                    })?;
                            }
                            StripeTilePayload::Decoded(tiles) => {
                                let w = writer
                                    .as_mut()
                                    .expect("decoded GeoTIFF writer initialized before thread spawn");

                                // Crop & upscale any parent fallback tiles off the Tokio runtime.
                                let fallback_count = tiles
                                    .iter()
                                    .filter(|(target, got, _)| got.level < target.level)
                                    .count();

                                let cropped_tiles: Vec<(KeyholeTile, Arc<DecodedRgb>)> =
                                    if fallback_count >= 4 {
                                        let workers = std::thread::available_parallelism()
                                            .map(|n| n.get())
                                            .unwrap_or(4)
                                            .clamp(1, 16)
                                            .min(tiles.len());
                                        let chunk_size = tiles.len().div_ceil(workers);
                                        type CroppedTileChunk =
                                            Result<Vec<(KeyholeTile, Arc<DecodedRgb>)>>;
                                        let slices: Vec<CroppedTileChunk> =
                                            std::thread::scope(|scope| {
                                                let mut handles = Vec::with_capacity(workers);
                                                for chunk in tiles.chunks(chunk_size) {
                                                    handles.push(scope.spawn(move || {
                                                        let mut out =
                                                            Vec::with_capacity(chunk.len());
                                                        for (target, got, src_rgb) in chunk {
                                                            let rgb = if got.level < target.level {
                                                                Arc::new(DecodedRgb::Owned(
                                                                    crop_and_upscale_parent(
                                                                        src_rgb
                                                                            .as_rgb_tile()
                                                                            .as_slice(),
                                                                        got,
                                                                        target,
                                                                        writer_resample,
                                                                    )?,
                                                                ))
                                                            } else {
                                                                Arc::clone(src_rgb)
                                                            };
                                                            out.push((target.clone(), rgb));
                                                        }
                                                        Ok(out)
                                                    }));
                                                }
                                                handles
                                                    .into_iter()
                                                    .map(|h| {
                                                        h.join().unwrap_or_else(|_| {
                                                            Err(GehiError::io(
                                                                "Fallback tile crop worker panicked",
                                                            ))
                                                        })
                                                    })
                                                    .collect()
                                            });
                                        let mut merged = Vec::with_capacity(tiles.len());
                                        for part in slices {
                                            merged.extend(part?);
                                        }
                                        merged
                                    } else {
                                        let mut out = Vec::with_capacity(tiles.len());
                                        for (target, got, src_rgb) in tiles {
                                            if got.level < target.level {
                                                let cropped = crop_and_upscale_parent(
                                                    src_rgb.as_rgb_tile().as_slice(),
                                                    &got,
                                                    &target,
                                                    writer_resample,
                                                )?;
                                                out.push((
                                                    target,
                                                    Arc::new(DecodedRgb::Owned(cropped)),
                                                ));
                                            } else {
                                                out.push((target, src_rgb));
                                            }
                                        }
                                        out
                                    };

                                let tile_refs: Vec<(KeyholeTile, &RgbTile)> = cropped_tiles
                                    .iter()
                                    .map(|(t, rgb)| (t.clone(), rgb.as_rgb_tile()))
                                    .collect();

                                w.write_stripe_from_tiles(
                                    job.stripe_row,
                                    &tile_refs,
                                    writer_clip_aoi.as_ref(),
                                )?;

                                if let Some(ref mut acc) = preview_acc {
                                    acc.ingest_stripe(
                                        job.stripe_row,
                                        &tile_refs,
                                        writer_clip_aoi.as_ref(),
                                    );
                                }
                            }
                        }

                        emit_progress(
                            writer_progress.as_ref(),
                            ProgressPhase::WritingRaster,
                            job.stripe_row + 1,
                            stripes_total,
                            job.missing_tiles,
                            job.cached_hits,
                            job.bytes_downloaded,
                            format!(
                                "Wrote GeoTIFF stripe {}/{}",
                                job.stripe_row + 1,
                                stripes_total
                            ),
                        );
                    }

                    if writer_abort_t.load(Ordering::Acquire) {
                        return Err(GehiError::cancelled("GeoTIFF writer aborted"));
                    }

                    let writer = match writer {
                        Some(w) => w,
                        None => StreamingGeoTiffWriter::create_jpeg_passthrough(
                            &writer_out_path,
                            grid,
                            JpegPassthroughOptions {
                                bigtiff: writer_bigtiff,
                                world_file: writer_world_file,
                                ..JpegPassthroughOptions::default()
                            },
                        )?,
                    };
                    let report = writer.finish_with_overwrite(writer_overwrite)?;
                    Ok((report, preview_acc))
                },
            )
            .map_err(|e| GehiError::io(format!("Failed to spawn GeoTIFF writer thread: {e}")))?;

        // Isolated per-download telemetry (never polluted by concurrent jobs on the same engine).
        let job_telemetry = Arc::new(JobTelemetry::default());

        // Track per-tile stats across stripes (a boundary tile can touch 2 stripes, so count once!).
        let mut seen_target_plans: HashSet<usize> = HashSet::with_capacity(total_tiles);
        let mut actual_date_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut used_providers: BTreeMap<u32, String> = BTreeMap::new();
        let mut exact_date_tiles = 0usize;
        let mut runtime_missing_tiles = total_tiles.saturating_sub(resolved_tiles);
        let mut tile_cached_hits = 0usize;

        // P1: Reusable 196 KiB tile buffer pool for decoded GeoTIFFs (zero-decode HeaderOnly for pass-through).
        let decode_mode = if use_jpeg_passthrough {
            TileDecodeMode::HeaderOnly
        } else {
            TileDecodeMode::DecodePooled(TileBufferPool::new(DEFAULT_TILE_POOL_CAPACITY))
        };

        // Sliding lookahead window across stripes with bounded decoded-RAM budget and dynamic
        // egress-scaled concurrency so HTTP/2 pipes stay 100% saturated with zero stripe barriers.
        let max_in_flight = self.max_tile_in_flight();
        let max_prefetch_tiles = (max_in_flight * 3).clamp(512, 4096);
        let effective_prefetch_cap = if use_jpeg_passthrough {
            max_prefetch_tiles
        } else {
            let max_ram_tiles = (MAX_LOOKAHEAD_DECODED_RAM_BYTES / DECODED_TILE_BYTES).max(1);
            max_prefetch_tiles.min(max_ram_tiles)
        };

        enum CompletedTileData {
            Decoded(Arc<DecodedRgb>),
            RawJpeg(Arc<Vec<u8>>),
        }

        let mut source_enqueued: Vec<bool> = vec![false; sources.len()];
        let mut active_source_count: usize = 0;
        let mut completed_source_count: usize = 0;
        let mut pending_fetch_queue: VecDeque<usize> = VecDeque::new();
        let mut completed_sources: HashMap<
            usize,
            Option<(DatedTileRecord, CompletedTileData, bool)>,
        > = HashMap::new();
        let mut join_set: JoinSet<(usize, Result<Option<FetchedSourcePayloadEx>>)> = JoinSet::new();

        let mut next_admit_stripe = 0usize;
        let mut next_assemble_stripe = 0usize;
        let mut pending_write_job: Option<StripeWriteJob> = None;
        let mut pipeline_err: Option<GehiError> = None;
        let mut writer_closed = false;

        loop {
            if is_cancelled(cancel) {
                pipeline_err = Some(GehiError::cancelled("Operation cancelled by caller"));
                break;
            }

            // 1. Admit lookahead stripes and immediately dispatch any consecutive completed stripes
            //    to the dedicated writer thread (freeing finished sources' RAM immediately).
            loop {
                while next_admit_stripe < stripes_total {
                    let stripes_ahead = next_admit_stripe.saturating_sub(next_assemble_stripe);
                    let must_admit = next_admit_stripe == next_assemble_stripe;
                    if !must_admit {
                        let new_sources = stripe_unique_sources[next_admit_stripe]
                            .iter()
                            .filter(|&&sid| !source_enqueued[sid])
                            .count();
                        let within_stripe_window = stripes_ahead < LOOKAHEAD_STRIPES
                            || (active_source_count < max_in_flight
                                && stripes_ahead < MAX_LOOKAHEAD_STRIPES_NARROW);
                        let within_ram_budget =
                            active_source_count + new_sources <= effective_prefetch_cap;
                        if !within_stripe_window || !within_ram_budget {
                            break;
                        }
                    }

                    for &sid in &stripe_unique_sources[next_admit_stripe] {
                        if !source_enqueued[sid] {
                            source_enqueued[sid] = true;
                            active_source_count += 1;
                            pending_fetch_queue.push_back(sid);
                        }
                    }
                    next_admit_stripe += 1;
                }

                if pending_write_job.is_none()
                    && next_assemble_stripe < next_admit_stripe
                    && stripe_pending[next_assemble_stripe] == 0
                {
                    let stripe_row = next_assemble_stripe;
                    let indices = &stripe_plan_indices[stripe_row];
                    let mut decoded_stripe_tiles: Vec<(KeyholeTile, KeyholeTile, Arc<DecodedRgb>)> =
                        if use_jpeg_passthrough {
                            Vec::new()
                        } else {
                            Vec::with_capacity(indices.len())
                        };
                    let mut raw_stripe_tiles: Vec<(KeyholeTile, Arc<Vec<u8>>)> =
                        if use_jpeg_passthrough {
                            Vec::with_capacity(indices.len())
                        } else {
                            Vec::new()
                        };

                    for &plan_idx in indices {
                        let plan = &plans[plan_idx];
                        let Some(ref got_tile) = plan.got_tile else {
                            continue;
                        };
                        let Some(sid) = plan_source_ids[plan_idx] else {
                            continue;
                        };
                        let first_visit = seen_target_plans.insert(plan_idx);

                        match completed_sources.get(&sid).and_then(|opt| opt.as_ref()) {
                            Some((actual_rec, tile_data, from_cache)) => {
                                if first_visit {
                                    if *from_cache {
                                        tile_cached_hits += 1;
                                    }
                                    let iso = actual_rec.packed_date.to_iso();
                                    *actual_date_counts.entry(iso).or_insert(0) += 1;
                                    if opts
                                        .target_date
                                        .is_none_or(|td| td == actual_rec.packed_date)
                                    {
                                        exact_date_tiles += 1;
                                    }
                                    if actual_rec.provider != 0
                                        && let Some(copy) =
                                            loaded.parsed.providers.get(&actual_rec.provider)
                                    {
                                        used_providers
                                            .entry(actual_rec.provider)
                                            .or_insert_with(|| copy.clone());
                                    }
                                }
                                match tile_data {
                                    CompletedTileData::Decoded(src_rgb) => {
                                        decoded_stripe_tiles.push((
                                            plan.target_tile.clone(),
                                            got_tile.clone(),
                                            Arc::clone(src_rgb),
                                        ));
                                    }
                                    CompletedTileData::RawJpeg(raw_jpeg) => {
                                        raw_stripe_tiles
                                            .push((plan.target_tile.clone(), Arc::clone(raw_jpeg)));
                                    }
                                }
                            }
                            None => {
                                if first_visit {
                                    runtime_missing_tiles += 1;
                                }
                            }
                        }
                    }

                    // Release sources that are no longer needed by any subsequent stripe.
                    for &sid in &stripe_unique_sources[stripe_row] {
                        sources[sid].remaining_stripes =
                            sources[sid].remaining_stripes.saturating_sub(1);
                        if sources[sid].remaining_stripes == 0 {
                            completed_sources.remove(&sid);
                            active_source_count = active_source_count.saturating_sub(1);
                        }
                    }

                    next_assemble_stripe += 1;

                    let payload = if use_jpeg_passthrough {
                        StripeTilePayload::RawJpeg(raw_stripe_tiles)
                    } else {
                        StripeTilePayload::Decoded(decoded_stripe_tiles)
                    };

                    let job = StripeWriteJob {
                        stripe_row,
                        payload,
                        missing_tiles: runtime_missing_tiles,
                        cached_hits: tile_cached_hits,
                        bytes_downloaded: job_telemetry.bytes_downloaded(),
                    };

                    match stripe_tx.try_send(job) {
                        Ok(()) => {
                            // Writer accepted immediately — continue loop to admit & assemble more.
                            continue;
                        }
                        Err(TrySendError::Full(job)) => {
                            pending_write_job = Some(job);
                            break;
                        }
                        Err(TrySendError::Closed(_)) => {
                            writer_closed = true;
                            break;
                        }
                    }
                } else {
                    break;
                }
            }

            if writer_closed {
                break;
            }

            // 2. Keep the async network fetch pipeline continuously saturated up to max_in_flight.
            //    When <= 32 sources remain, steer tail requests onto low-RTT fast egress slots.
            while join_set.len() < max_in_flight {
                let Some(sid) = pending_fetch_queue.pop_front() else {
                    break;
                };
                let egress = Arc::clone(&self.egress);
                let cache = Arc::clone(&self.cache);
                let telemetry = Arc::clone(&self.telemetry);
                let job_tel = Arc::clone(&job_telemetry);
                let decode_sem = Arc::clone(&self.decode_sem);
                let base_override = self.config.base_url_override.clone();
                let ks = Arc::clone(&loaded.parsed.keystream);
                let path = sources[sid].got_path.clone();
                let candidates = sources[sid].candidates.clone();
                let mode = decode_mode.clone();
                let remaining_sources = sources.len().saturating_sub(completed_source_count);
                let prefer_fast = remaining_sources <= 32;

                join_set.spawn(async move {
                    let res = fetch_candidate_chain_ex(
                        &egress,
                        &cache,
                        &telemetry,
                        Some(&job_tel),
                        &decode_sem,
                        base_override.as_deref(),
                        &path,
                        &candidates,
                        &ks,
                        mode,
                        prefer_fast,
                    )
                    .await;
                    (sid, res)
                });
            }

            // 3. Done once all stripes are assembled, handed to writer, and all fetches completed.
            if next_assemble_stripe >= stripes_total
                && pending_write_job.is_none()
                && join_set.is_empty()
            {
                break;
            }

            // 4. Concurrently wait for EITHER writer channel capacity OR next completed tile fetch.
            tokio::select! {
                biased;
                reserve_res = stripe_tx.reserve(), if pending_write_job.is_some() => {
                    match reserve_res {
                        Ok(permit) => {
                            if let Some(job) = pending_write_job.take() {
                                permit.send(job);
                            }
                        }
                        Err(_) => {
                            writer_closed = true;
                            break;
                        }
                    }
                }
                Some(joined) = join_set.join_next(), if !join_set.is_empty() => {
                    match joined {
                        Ok((sid, Ok(payload))) => {
                            completed_source_count += 1;
                            let stored = if use_jpeg_passthrough {
                                payload.map(|(rec, jpeg, _rgb_opt, from_cache)| {
                                    (rec, CompletedTileData::RawJpeg(jpeg), from_cache)
                                })
                            } else {
                                // Drop raw JPEG bytes immediately; keep only pooled decoded RGB in lookahead.
                                payload.and_then(|(rec, _jpeg, rgb_opt, from_cache)| {
                                    rgb_opt.map(|rgb| (rec, CompletedTileData::Decoded(rgb), from_cache))
                                })
                            };
                            completed_sources.insert(sid, stored);
                            for &dep_stripe in &sources[sid].dependent_stripes {
                                stripe_pending[dep_stripe] =
                                    stripe_pending[dep_stripe].saturating_sub(1);
                            }
                        }
                        Ok((_sid, Err(err))) => {
                            pipeline_err = Some(err);
                            break;
                        }
                        Err(join_err) => {
                            pipeline_err = Some(GehiError::network(format!(
                                "Tile fetch task join failure: {join_err}"
                            )));
                            break;
                        }
                    }
                }
            }
        }

        if pipeline_err.is_some() || writer_closed {
            join_set.abort_all();
            writer_abort.store(true, Ordering::Release);
        }
        drop(stripe_tx);

        // Join writer OS thread off the Tokio runtime so final TIFF fsync/persist never blocks async I/O.
        let writer_join = tokio::task::spawn_blocking(move || writer_handle.join())
            .await
            .map_err(|e| GehiError::io(format!("GeoTIFF writer join task failed: {e}")))?;

        if let Some(err) = pipeline_err {
            return Err(err);
        }

        let (write_report, preview_acc) =
            writer_join.map_err(|_| GehiError::io("GeoTIFF writer thread panicked"))??;

        let tile_http_fetches = job_telemetry.downloaded_tiles();

        let mut final_crs = write_report.crs.clone();
        let mut final_width = write_report.width;
        let mut final_height = write_report.height;
        let mut final_geotransform = write_report.geotransform;
        let mut final_bounds = grid.bounds();
        let mut final_bytes = write_report.bytes_written;
        let mut world_file_path = write_report.world_file_path;

        if let Some(ref target_crs) = opts.target_crs {
            let trimmed = target_crs.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("EPSG:4326") {
                emit_progress(
                    progress,
                    ProgressPhase::Reprojecting,
                    0,
                    1,
                    runtime_missing_tiles,
                    tile_cached_hits,
                    job_telemetry.bytes_downloaded(),
                    format!("Reprojecting GeoTIFF to {trimmed}"),
                );
                let out_path_owned = out_path.to_path_buf();
                let trimmed_owned = trimmed.to_owned();
                let gdalwarp_bin_owned = self.config.gdalwarp_bin.clone();
                let want_world_file = opts.world_file;
                let (warped_meta, regenerated_tfw) = tokio::task::spawn_blocking(move || {
                    reproject_with_gdalwarp(
                        &out_path_owned,
                        &out_path_owned,
                        &trimmed_owned,
                        gdalwarp_bin_owned.as_deref(),
                    )?;
                    // Re-read actual warped width, height, geotransform, and bounds!
                    let meta =
                        inspect_geotiff_metadata(&out_path_owned, gdalwarp_bin_owned.as_deref())?;
                    let tfw = if want_world_file {
                        Some(write_world_file_from_geotransform(
                            &out_path_owned,
                            &meta.geotransform,
                            true,
                        )?)
                    } else {
                        None
                    };
                    Ok::<_, GehiError>((meta, tfw))
                })
                .await
                .map_err(|e| GehiError::io(format!("gdalwarp task join failure: {e}")))??;

                final_crs = trimmed.to_owned();
                final_width = warped_meta.width;
                final_height = warped_meta.height;
                final_geotransform = warped_meta.geotransform;
                final_bounds = warped_meta.bounds;
                if let Some(tfw) = regenerated_tfw {
                    world_file_path = Some(tfw);
                }
                final_bytes = std::fs::metadata(out_path)
                    .map(|m| m.len())
                    .unwrap_or(final_bytes);
            }
        }

        let preview_png_path =
            if let (Some(preview_path), Some(acc)) = (opts.preview_png.as_ref(), preview_acc) {
                let preview_path_owned = preview_path.clone();
                let max_edge = opts.preview_max_edge.max(1);
                let overwrite = opts.overwrite;
                tokio::task::spawn_blocking(move || {
                    write_preview_png_with_overwrite(
                        &preview_path_owned,
                        &acc.data,
                        acc.width,
                        acc.height,
                        acc.bands,
                        max_edge,
                        overwrite,
                    )
                })
                .await
                .map_err(|e| GehiError::io(format!("Preview PNG task join failure: {e}")))??;
                Some(preview_path.clone())
            } else {
                None
            };

        let fetched_or_resolved = total_tiles.saturating_sub(runtime_missing_tiles);
        let exact_date_ratio = if fetched_or_resolved == 0 {
            0.0
        } else {
            exact_date_tiles as f64 / fetched_or_resolved as f64
        };

        // Ensure cached_tiles reflects dedup + L1/L3 cache hits cleanly.
        let cached_tiles = fetched_or_resolved.saturating_sub(tile_http_fetches);
        let actual_dates: Vec<String> = actual_date_counts.keys().cloned().collect();

        let provenance = ProvenanceReport {
            tool: "gehi".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            created_at_utc: Utc::now().to_rfc3339(),
            dbroot_id: loaded.parsed.root_id.clone(),
            quadtree_version: loaded.parsed.quadtree_version,
            zoom,
            target_date: opts.target_date.map(PackedDate::to_iso),
            match_policy: opts.match_policy,
            bounds: final_bounds,
            crs: final_crs.clone(),
            geotransform: final_geotransform,
            width: final_width,
            height: final_height,
            bands: write_report.bands,
            total_tiles,
            downloaded_tiles: tile_http_fetches,
            cached_tiles,
            missing_tiles: runtime_missing_tiles,
            fallback_zoom_tiles,
            unique_urls,
            dedup_saved,
            exact_date_ratio,
            actual_date_counts,
            providers: used_providers,
        };

        let provenance_path = if opts.write_provenance || opts.provenance_path.is_some() {
            let dest = opts
                .provenance_path
                .clone()
                .unwrap_or_else(|| out_path.with_extension("provenance.json"));
            write_json_atomic(&dest, &provenance, opts.overwrite)?;
            Some(dest)
        } else {
            None
        };

        emit_progress(
            progress,
            ProgressPhase::Completed,
            stripes_total,
            stripes_total,
            runtime_missing_tiles,
            cached_tiles,
            job_telemetry.bytes_downloaded(),
            "Download completed",
        );

        Ok(DownloadReport {
            out_path: out_path.to_path_buf(),
            crs: final_crs,
            width: final_width,
            height: final_height,
            bands: write_report.bands,
            bytes_written: final_bytes,
            geotransform: final_geotransform,
            bounds: final_bounds,
            total_tiles,
            resolved_tiles,
            downloaded_tiles: tile_http_fetches,
            cached_tiles,
            missing_tiles: runtime_missing_tiles,
            fallback_zoom_tiles,
            unique_urls,
            dedup_saved,
            exact_date_ratio,
            actual_dates,
            world_file_path,
            preview_png_path,
            provenance_path,
            provenance,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Fetches and composites an in-memory [`RasterBuffer`] (RGB8 or RGBA8) for `aoi` at `zoom`,
    /// enforcing `max_raster_bytes` OOM protection before allocation.
    pub async fn fetch_raster_buffer(
        &self,
        aoi: &Aoi,
        zoom: u8,
        opts: &DownloadOptions,
    ) -> Result<RasterBuffer> {
        validate_fallback_levels(opts.fallback_levels)?;
        let tiles =
            self.enumerate_tiles_with_budget(aoi, zoom, opts.max_tiles, opts.force_no_limit)?;
        let grid = RasterGridSpec::from_bbox(&aoi.bounds(), zoom)?;
        let bands: usize = if opts.alpha { 4 } else { 3 };
        let buf_len = (grid.width as usize)
            .checked_mul(grid.height as usize)
            .and_then(|v| v.checked_mul(bands))
            .ok_or_else(|| GehiError::budget_exceeded("RasterBuffer allocation size overflow"))?;
        let max_raster_bytes = self.effective_max_raster_bytes(opts.max_raster_bytes);
        if (buf_len as u64) > max_raster_bytes {
            return Err(GehiError::budget_exceeded(format!(
                "RasterBuffer requires {buf_len} bytes ({}x{}x{bands}), exceeding max_raster_bytes ({max_raster_bytes})",
                grid.width, grid.height
            ))
            .with_hint(
                "Use download_geotiff for streaming O(width) disk output, lower zoom, or raise max_raster_bytes.",
            ));
        }

        let loaded = self.ensure_dbroot(false).await?;
        let (plans, _) = self
            .resolve_tiles_from_list(
                &loaded.parsed,
                &tiles,
                opts.target_date,
                opts.match_policy,
                opts.max_date_diff_days,
                opts.fallback_levels,
                None,
                false,
            )
            .await?;

        let fetched = self.fetch_tiles(&plans, true).await?;
        let mut data = vec![0u8; buf_len];

        let width = grid.width as usize;
        let mut resolved_tiles = 0usize;
        let mut missing_tiles = 0usize;
        let mut actual_dates: BTreeSet<String> = BTreeSet::new();

        for item in &fetched {
            let Some(ref rgb) = item.rgb else {
                missing_tiles += 1;
                continue;
            };
            resolved_tiles += 1;
            if let Some(ref rec) = item.actual_record {
                actual_dates.insert(rec.packed_date.to_iso());
            }

            // Re-resample if caller asked for Bilinear on a fallback tile (fetch_tiles uses Nearest).
            let resampled_opt = if opts.resample_mode != ResampleMode::Nearest
                && item.plan.is_fallback_zoom
                && let Some(ref got) = item.plan.got_tile
                && let Some(ref raw_jpeg) = item.jpeg_bytes
            {
                let parent_rgb = validate_and_decode_jpeg(raw_jpeg)?;
                Some(crop_and_upscale_parent(
                    parent_rgb.as_slice(),
                    got,
                    &item.plan.target_tile,
                    opts.resample_mode,
                )?)
            } else {
                None
            };
            let tile_rgb = resampled_opt.as_ref().unwrap_or(rgb);

            let (tile_x, tile_y) = grid.tile_top_left_global_px(&item.plan.target_tile);
            let ox0 = tile_x.max(grid.raster_x0);
            let ox1 = (tile_x + TILE_SIZE as i64).min(grid.raster_x1);
            let oy0 = tile_y.max(grid.raster_y0);
            let oy1 = (tile_y + TILE_SIZE as i64).min(grid.raster_y1);
            if ox0 >= ox1 || oy0 >= oy1 {
                continue;
            }

            let src_x0 = (ox0 - tile_x) as usize;
            let dst_x0 = (ox0 - grid.raster_x0) as usize;
            let copy_w = (ox1 - ox0) as usize;

            for gy in oy0..oy1 {
                let src_y = (gy - tile_y) as usize;
                let dst_y = (gy - grid.raster_y0) as usize;
                let src_base = (src_y * TILE_SIZE + src_x0) * 3;
                let dst_base = (dst_y * width + dst_x0) * bands;
                if bands == 3 {
                    data[dst_base..dst_base + copy_w * 3]
                        .copy_from_slice(&tile_rgb.data[src_base..src_base + copy_w * 3]);
                } else {
                    for i in 0..copy_w {
                        let s = src_base + i * 3;
                        let d = dst_base + i * 4;
                        data[d] = tile_rgb.data[s];
                        data[d + 1] = tile_rgb.data[s + 1];
                        data[d + 2] = tile_rgb.data[s + 2];
                        data[d + 3] = 255;
                    }
                }
            }
        }

        if opts.clip_to_aoi && matches!(aoi, Aoi::Geometry { .. }) {
            for py in 0..grid.height {
                let row_off = (py as usize) * width * bands;
                for px in 0..grid.width {
                    let idx = row_off + (px as usize) * bands;
                    if bands == 4 && data[idx + 3] == 0 {
                        continue;
                    }
                    let (lon, lat) = grid.pixel_center_lon_lat(px, py);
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

        Ok(RasterBuffer {
            width: grid.width,
            height: grid.height,
            bands,
            data,
            grid,
            bounds: grid.bounds(),
            crs: "EPSG:4326".to_owned(),
            total_tiles: fetched.len(),
            resolved_tiles,
            missing_tiles,
            actual_dates: actual_dates.into_iter().collect(),
        })
    }

    /// Renders a 256×256 Web Mercator (EPSG:3857) XYZ slippy tile `(z, x, y)` as RGBA8 + PNG bytes.
    pub async fn render_xyz_tile(
        &self,
        date: PackedDate,
        z: u8,
        x: u32,
        y: u32,
        match_policy: DateMatchPolicy,
    ) -> Result<RenderedXyzTile> {
        let bounds = xyz_tile_bounds(z, x, y)?;
        let aoi = Aoi::from_bbox(bounds);

        let resolve_opts = ResolveOptions {
            target_date: Some(date),
            match_policy,
            max_date_diff_days: None,
            fallback_levels: 4,
            max_tiles: None,
        };
        let plans = self.resolve_tiles(&aoi, z, &resolve_opts).await?;
        let fetched = self.fetch_tiles(&plans, true).await?;

        let mut actual_dates: BTreeSet<String> = BTreeSet::new();
        let mut decoded_pairs: Vec<(KeyholeTile, &RgbTile)> = Vec::new();
        for item in &fetched {
            if let Some(ref rgb) = item.rgb {
                if let Some(ref rec) = item.actual_record {
                    actual_dates.insert(rec.packed_date.to_iso());
                }
                decoded_pairs.push((item.plan.target_tile.clone(), rgb));
            }
        }

        let rgba = render_xyz_rgba(z, x, y, &decoded_pairs)?;
        let png_bytes = encode_rgba_png(&rgba, TILE_SIZE as u32, TILE_SIZE as u32)?;

        Ok(RenderedXyzTile {
            z,
            x,
            y,
            bounds,
            rgba,
            png_bytes,
            source_tiles: decoded_pairs.len(),
            actual_dates: actual_dates.into_iter().collect(),
        })
    }
}

/// Checks ALL output paths (`out_path`, `.tfw`, `preview_png`, `.provenance.json`) when `overwrite == false`.
pub(crate) fn check_download_outputs_overwrite(
    out_path: &Path,
    opts: &DownloadOptions,
) -> Result<()> {
    if opts.overwrite {
        return Ok(());
    }
    let mut targets: Vec<(&str, PathBuf)> = vec![("GeoTIFF output", out_path.to_path_buf())];
    if opts.world_file {
        targets.push(("world file (.tfw)", out_path.with_extension("tfw")));
    }
    if let Some(ref preview) = opts.preview_png {
        targets.push(("preview PNG", preview.clone()));
    }
    if opts.write_provenance || opts.provenance_path.is_some() {
        let prov = opts
            .provenance_path
            .clone()
            .unwrap_or_else(|| out_path.with_extension("provenance.json"));
        targets.push(("provenance JSON", prov));
    }

    for (label, path) in targets {
        if path.exists() {
            return Err(GehiError::invalid_input(format!(
                "Refusing to overwrite existing {label} '{}'",
                path.display()
            ))
            .with_hint(
                "Set overwrite=true (or pass --overwrite) to replace existing output files, or choose a different output path.",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_progress(
    cb: Option<&ProgressCallback>,
    phase: ProgressPhase,
    completed: usize,
    total: usize,
    failed: usize,
    cached: usize,
    bytes_downloaded: u64,
    message: impl Into<String>,
) {
    if let Some(cb) = cb {
        cb(ProgressEvent {
            phase,
            completed,
            total,
            failed,
            cached,
            bytes_downloaded,
            message: message.into(),
        });
    }
}

pub(crate) fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    overwrite: bool,
) -> Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let payload = serde_json::to_vec_pretty(value)
        .map_err(|e| GehiError::io(format!("Failed to serialize JSON report: {e}")))?;

    let mut tmp = NamedTempFile::new_in(&parent)?;
    std::io::Write::write_all(&mut tmp, &payload)?;
    tmp.as_file().sync_all()?;
    if overwrite {
        tmp.persist(path).map_err(|e| {
            GehiError::io(format!(
                "Failed to persist JSON file '{}': {}",
                path.display(),
                e.error
            ))
        })?;
    } else {
        tmp.persist_noclobber(path).map_err(|e| {
            if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                GehiError::invalid_input(format!(
                    "Refusing to overwrite existing JSON file '{}'",
                    path.display()
                ))
            } else {
                GehiError::io(format!(
                    "Failed to persist JSON file '{}': {}",
                    path.display(),
                    e.error
                ))
            }
        })?;
    }
    Ok(())
}
