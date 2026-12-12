use super::{
    BatchOptions, DECODED_TILE_BYTES, DecodedSourceTile, JobLedger, JobLedgerEntry,
    MAX_CONCURRENT_WRITERS, TaskLedgerStatus, validate_no_duplicate_batch_outputs,
};
use crate::bfs::fetch_packets_bfs;
use crate::engine::GehiEngine;
use crate::engine::download::{check_download_outputs_overwrite, emit_progress, write_json_atomic};
use crate::engine::preview::PreviewAccumulator;
use crate::engine::resolve::{
    check_cancelled, fetch_candidate_chain, is_cancelled, source_fetch_key,
    validate_fallback_levels,
};
use crate::engine::types::{
    BatchDownloadTask, BatchTaskResult, DownloadReport, FetchedSourcePayload, JobTelemetry,
    ProgressCallback, ProgressPhase, ProvenanceReport, TilePlan,
};
use crate::error::{ErrorCode, GehiError, Result};
use crate::proto::DatedTileRecord;
use crate::raster::{
    GeoTiffWriterOptions, RasterGridSpec, RgbTile, StreamingGeoTiffWriter, crop_and_upscale_parent,
    inspect_geotiff_metadata, reproject_with_gdalwarp, write_preview_png_with_overwrite,
    write_world_file_from_geotransform,
};
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use chrono::Utc;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

impl GehiEngine {
    /// Executes a batch of GeoTIFF download tasks using the **Global Flattened Batch Scheduler**:
    /// - Phase 1: Joint BFS `qp-*` packet pass across all tasks.
    /// - Phase 2: Flattened concurrent tile fetch + decode stream across active tasks with
    ///   `Arc<RgbTile>` fan-out so shared URLs are fetched & decoded strictly once.
    pub async fn download_batch(
        &self,
        tasks: Vec<BatchDownloadTask>,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchTaskResult>> {
        self.download_batch_with_options(tasks, &BatchOptions::default(), cancel, progress)
            .await
    }

    /// One-click resume for a batch job persisted in `job_dir`:
    /// - Skips tasks marked `done` whose output file exists and is non-empty.
    /// - When `retry_only_retryable == true`, also skips `failed` tasks with `retryable == false`.
    /// - Re-runs all remaining `pending`/`failed` tasks through the Global Flattened Batch Scheduler.
    pub async fn resume_batch(
        &self,
        job_dir: &Path,
        tasks: Vec<BatchDownloadTask>,
        retry_only_retryable: bool,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchTaskResult>> {
        let opts = BatchOptions {
            job_dir: Some(job_dir.to_path_buf()),
            retry_only_retryable,
            ..BatchOptions::default()
        };
        self.download_batch_with_options(tasks, &opts, cancel, progress)
            .await
    }

    /// Executes a batch of GeoTIFF download tasks with explicit [`BatchOptions`] (wave concurrency,
    /// RAM budget, and optional persistent [`JobLedger`] in `job_dir`).
    pub async fn download_batch_with_options(
        &self,
        tasks: Vec<BatchDownloadTask>,
        batch_opts: &BatchOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchTaskResult>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        check_cancelled(cancel.as_ref())?;

        // Check duplicate output paths up front before doing any network work.
        validate_no_duplicate_batch_outputs(&tasks)?;

        let mut ledger = match batch_opts.job_dir.as_ref() {
            Some(dir) => Some(JobLedger::open(dir)?),
            None => None,
        };

        let task_count = tasks.len();
        let mut results: Vec<Option<BatchTaskResult>> = vec![None; task_count];
        let mut runnable_indices: Vec<usize> = Vec::with_capacity(task_count);

        // Resume filtering + upfront per-task validation (budget, fallback, overwrite).
        struct PreparedTask {
            task_idx: usize,
            grid: RasterGridSpec,
            plans: Vec<TilePlan>,
            unique_sids: Vec<usize>,
            plan_sids: Vec<Option<usize>>,
            started: Instant,
        }

        let mut pre_validated: Vec<(usize, Vec<KeyholeTile>, RasterGridSpec)> = Vec::new();

        for (idx, task) in tasks.iter().enumerate() {
            // Check ledger resume state.
            if let Some(ref led) = ledger
                && let Some(prev) = led.get(&task.id)
            {
                if prev.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
                {
                    results[idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: None,
                    });
                    continue;
                }
                if batch_opts.retry_only_retryable
                    && prev.status == TaskLedgerStatus::Failed
                    && !prev.retryable
                {
                    results[idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(GehiError::invalid_input(
                            prev.error_message
                                .clone()
                                .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                        )),
                    });
                    continue;
                }
            }

            if let Some(ref mut led) = ledger {
                led.record(JobLedgerEntry {
                    task_id: task.id.clone(),
                    status: TaskLedgerStatus::Pending,
                    out_path: task.out_path.clone(),
                    error_code: None,
                    error_message: None,
                    retryable: true,
                    provenance: None,
                    updated_at_utc: Utc::now().to_rfc3339(),
                })?;
            }

            let validation = (|| -> Result<(Vec<KeyholeTile>, RasterGridSpec)> {
                validate_fallback_levels(task.options.fallback_levels)?;
                check_download_outputs_overwrite(&task.out_path, &task.options)?;
                let tiles = self.enumerate_tiles_with_budget(
                    &task.aoi,
                    task.zoom,
                    task.options.max_tiles,
                    task.options.force_no_limit,
                )?;
                let grid = RasterGridSpec::from_bbox(&task.aoi.bounds(), task.zoom)?;
                Ok((tiles, grid))
            })();

            match validation {
                Ok((tiles, grid)) => {
                    runnable_indices.push(idx);
                    pre_validated.push((idx, tiles, grid));
                }
                Err(err) => {
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: task.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(err),
                    });
                }
            }
        }

        if pre_validated.is_empty() {
            if let Some(ref led) = ledger {
                let _ = led.write_failure_reports();
            }
            self.cache.flush().await?;
            return Ok(results
                .into_iter()
                .map(|r| r.expect("every task populated"))
                .collect());
        }

        // Phase 1: ONE Joint BFS `qp-*` packet pass across ALL runnable tasks simultaneously!
        emit_progress(
            progress.as_ref(),
            ProgressPhase::DbRoot,
            0,
            pre_validated.len(),
            0,
            0,
            0,
            "Loading dbRoot.v5 for batch",
        );
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel.as_ref())?;

        let mut all_unique_tiles_set: HashSet<String> = HashSet::new();
        let mut all_unique_tiles: Vec<KeyholeTile> = Vec::new();
        let mut max_fallback: u8 = 0;

        for (task_idx, tiles, _) in &pre_validated {
            max_fallback = max_fallback.max(tasks[*task_idx].options.fallback_levels);
            for t in tiles {
                if all_unique_tiles_set.insert(t.path.clone()) {
                    all_unique_tiles.push(t.clone());
                }
            }
        }

        emit_progress(
            progress.as_ref(),
            ProgressPhase::ResolvingPackets,
            0,
            all_unique_tiles.len(),
            0,
            0,
            0,
            format!(
                "Joint BFS packet resolution across {} batch tasks ({} unique tiles)",
                pre_validated.len(),
                all_unique_tiles.len()
            ),
        );

        let joint_tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &all_unique_tiles,
            max_fallback,
            cancel.as_ref(),
        )
        .await?;
        check_cancelled(cancel.as_ref())?;

        // Resolve each task's TilePlans from the shared joint BfsPacketTree and intern all
        // unique `(got_path, candidates)` sources into a global source table.
        let mut global_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut source_index: HashMap<String, usize> = HashMap::new();
        let mut prepared_tasks: Vec<PreparedTask> = Vec::with_capacity(pre_validated.len());

        for (task_idx, tiles, grid) in pre_validated {
            let task = &tasks[task_idx];
            let plans = self
                .resolve_tiles_from_tree(
                    &loaded.parsed,
                    &joint_tree,
                    &tiles,
                    task.options.target_date,
                    task.options.match_policy,
                    task.options.max_date_diff_days,
                    task.options.fallback_levels,
                    false,
                )
                .await?;

            let mut seen_sids: HashSet<usize> = HashSet::new();
            let mut unique_sids: Vec<usize> = Vec::new();
            let mut plan_sids: Vec<Option<usize>> = vec![None; plans.len()];
            for (p_idx, p) in plans.iter().enumerate() {
                if let Some(ref got) = p.got_tile
                    && !p.candidates.is_empty()
                {
                    let key = source_fetch_key(&got.path, &p.candidates);
                    let sid = if let Some(&existing) = source_index.get(&key) {
                        existing
                    } else {
                        let new_sid = global_sources.len();
                        source_index.insert(key, new_sid);
                        global_sources.push((got.path.clone(), p.candidates.clone()));
                        new_sid
                    };
                    if seen_sids.insert(sid) {
                        unique_sids.push(sid);
                    }
                    plan_sids[p_idx] = Some(sid);
                }
            }

            prepared_tasks.push(PreparedTask {
                task_idx,
                grid,
                plans,
                unique_sids,
                plan_sids,
                started: Instant::now(),
            });
        }

        // Phase 2: Continuous Sliding Window + Max-Overlap Greedy Admission!
        // Keeps up to `max_active` tasks active simultaneously within `max_ram_bytes`, feeding
        // ONE global concurrent fetch stream and dispatching each task's GeoTIFF write to a
        // bounded `spawn_blocking` writer pool the instant its last tile arrives.
        let max_active = batch_opts.max_active_tasks.clamp(1, 32);
        let max_ram = batch_opts.max_ram_bytes.max(DECODED_TILE_BYTES * 16);
        let max_active_sources = (max_ram / DECODED_TILE_BYTES).max(16) as usize;
        let max_in_flight = self.max_tile_in_flight();
        let max_queued_writers = max_active.max(MAX_CONCURRENT_WRITERS);

        enum SourcePayload {
            InFlight,
            Ready(Option<DecodedSourceTile>),
            Failed(GehiError),
        }

        struct SourceEntry {
            payload: SourcePayload,
            refcount: usize,
            dependents: Vec<usize>,
        }

        let mut pending_tasks: Vec<usize> = Vec::with_capacity(prepared_tasks.len());
        let mut huge_tasks: Vec<usize> = Vec::new();
        for (prep_idx, prep) in prepared_tasks.iter().enumerate() {
            if prep.unique_sids.len() > max_active_sources {
                huge_tasks.push(prep_idx);
            } else {
                pending_tasks.push(prep_idx);
            }
        }

        let mut active_tasks: HashMap<usize, usize> = HashMap::with_capacity(max_active);
        let mut source_states: HashMap<usize, SourceEntry> = HashMap::new();
        let mut fetch_queue: VecDeque<usize> = VecDeque::new();
        let mut fetch_join_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> =
            JoinSet::new();
        let mut writer_join_set: JoinSet<(usize, Result<DownloadReport>)> = JoinSet::new();
        let writer_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WRITERS));
        let batch_telemetry = Arc::new(JobTelemetry::default());

        let mut completed_tasks = 0usize;
        let mut failed_tasks = 0usize;
        let total_runnable = prepared_tasks.len();

        let dispatch_ready_geotiff =
            |prep_idx: usize,
             source_states: &mut HashMap<usize, SourceEntry>,
             writer_join_set: &mut JoinSet<(usize, Result<DownloadReport>)>| {
                let prep = &prepared_tasks[prep_idx];
                let task_idx = prep.task_idx;

                let mut fetch_err: Option<GehiError> = None;
                for &sid in &prep.unique_sids {
                    if let Some(entry) = source_states.get(&sid)
                        && let SourcePayload::Failed(ref err) = entry.payload
                    {
                        fetch_err = Some(err.clone());
                        break;
                    }
                }

                let task_tiles: HashMap<usize, Option<DecodedSourceTile>> = if fetch_err.is_none() {
                    let mut map = HashMap::with_capacity(prep.unique_sids.len());
                    for &sid in &prep.unique_sids {
                        if let Some(entry) = source_states.get(&sid)
                            && let SourcePayload::Ready(ref tile_opt) = entry.payload
                        {
                            map.insert(sid, tile_opt.clone());
                        }
                    }
                    map
                } else {
                    HashMap::new()
                };

                // Decrement refcounts and evict decoded tiles immediately when refcount hits 0.
                for &sid in &prep.unique_sids {
                    let evict = if let Some(entry) = source_states.get_mut(&sid) {
                        entry.refcount = entry.refcount.saturating_sub(1);
                        entry.refcount == 0
                    } else {
                        false
                    };
                    if evict {
                        source_states.remove(&sid);
                    }
                }

                if let Some(err) = fetch_err {
                    writer_join_set.spawn(async move { (task_idx, Err(err)) });
                    return;
                }

                let task = tasks[task_idx].clone();
                let grid = prep.grid;
                let plans = prep.plans.clone();
                let plan_sids = prep.plan_sids.clone();
                let dbroot_parsed = Arc::clone(&loaded.parsed);
                let gdalwarp_bin = self.config.gdalwarp_bin.clone();
                let max_raster_bytes =
                    self.effective_max_raster_bytes(task.options.max_raster_bytes);
                let started = prep.started;
                let sem = Arc::clone(&writer_sem);

                writer_join_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.expect("writer semaphore closed");
                    let res = tokio::task::spawn_blocking(move || {
                        finalize_streaming_task_geotiff(
                            &task,
                            grid,
                            &plans,
                            &plan_sids,
                            &task_tiles,
                            &dbroot_parsed,
                            gdalwarp_bin.as_deref(),
                            max_raster_bytes,
                            started,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(GehiError::io(format!(
                            "Batch GeoTIFF finalize task panicked: {e}"
                        )))
                    });
                    (task_idx, res)
                });
            };

        let spawn_fetch = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                           sid: usize| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = Arc::clone(&batch_telemetry);
            let decode_sem = Arc::clone(&self.decode_sem);
            let base_override = self.config.base_url_override.clone();
            let ks = Arc::clone(&loaded.parsed.keystream);
            let (path, candidates) = global_sources[sid].clone();
            js.spawn(async move {
                let res = fetch_candidate_chain(
                    &egress,
                    &cache,
                    &telemetry,
                    Some(&job_tel),
                    &decode_sem,
                    base_override.as_deref(),
                    &path,
                    &candidates,
                    &ks,
                    true,
                )
                .await;
                (sid, res)
            });
        };

        let admit_next_tasks =
            |pending_tasks: &mut Vec<usize>,
             active_tasks: &mut HashMap<usize, usize>,
             source_states: &mut HashMap<usize, SourceEntry>,
             fetch_queue: &mut VecDeque<usize>,
             writer_join_set: &mut JoinSet<(usize, Result<DownloadReport>)>| {
                while active_tasks.len() < max_active
                    && writer_join_set.len() < max_queued_writers
                    && !pending_tasks.is_empty()
                {
                    let mut best_pos: Option<usize> = None;
                    let mut best_score: (usize, std::cmp::Reverse<usize>) =
                        (0, std::cmp::Reverse(usize::MAX));

                    for (pos, &prep_idx) in pending_tasks.iter().enumerate() {
                        let sids = &prepared_tasks[prep_idx].unique_sids;
                        let mut overlap = 0usize;
                        let mut new_sources = 0usize;
                        for &sid in sids {
                            if source_states.contains_key(&sid) {
                                overlap += 1;
                            } else {
                                new_sources += 1;
                            }
                        }
                        if source_states.len() + new_sources > max_active_sources {
                            continue;
                        }
                        let score = (overlap, std::cmp::Reverse(new_sources));
                        if best_pos.is_none() || score > best_score {
                            best_pos = Some(pos);
                            best_score = score;
                        }
                    }

                    let Some(pos) = best_pos else {
                        break;
                    };
                    let prep_idx = pending_tasks.remove(pos);
                    let mut remaining = 0usize;

                    for &sid in &prepared_tasks[prep_idx].unique_sids {
                        if let Some(entry) = source_states.get_mut(&sid) {
                            entry.refcount += 1;
                            if matches!(entry.payload, SourcePayload::InFlight) {
                                entry.dependents.push(prep_idx);
                                remaining += 1;
                            }
                        } else {
                            source_states.insert(
                                sid,
                                SourceEntry {
                                    payload: SourcePayload::InFlight,
                                    refcount: 1,
                                    dependents: vec![prep_idx],
                                },
                            );
                            fetch_queue.push_back(sid);
                            remaining += 1;
                        }
                    }

                    if remaining == 0 {
                        dispatch_ready_geotiff(prep_idx, source_states, writer_join_set);
                    } else {
                        active_tasks.insert(prep_idx, remaining);
                    }
                }
            };

        while !active_tasks.is_empty()
            || !pending_tasks.is_empty()
            || !fetch_queue.is_empty()
            || !fetch_join_set.is_empty()
            || !writer_join_set.is_empty()
        {
            if is_cancelled(cancel.as_ref()) {
                fetch_join_set.abort_all();
                writer_join_set.abort_all();
                if let Some(ref led) = ledger {
                    let _ = led.write_failure_reports();
                }
                self.egress.enqueue_bbr_state(&self.cache);
                self.cache.flush().await?;
                return Err(GehiError::cancelled("Batch download cancelled"));
            }

            admit_next_tasks(
                &mut pending_tasks,
                &mut active_tasks,
                &mut source_states,
                &mut fetch_queue,
                &mut writer_join_set,
            );

            while fetch_join_set.len() < max_in_flight {
                let Some(sid) = fetch_queue.pop_front() else {
                    break;
                };
                spawn_fetch(&mut fetch_join_set, sid);
            }

            if fetch_join_set.is_empty() && writer_join_set.is_empty() {
                break;
            }

            tokio::select! {
                Some(joined) = fetch_join_set.join_next(), if !fetch_join_set.is_empty() => {
                    let (sid, outcome) = joined.map_err(|e| {
                        GehiError::network(format!("Batch GeoTIFF fetch task join failure: {e}"))
                    })?;
                    if let Err(ref err) = outcome
                        && err.code == ErrorCode::Cancelled
                    {
                        fetch_join_set.abort_all();
                        writer_join_set.abort_all();
                        if let Some(ref led) = ledger {
                            let _ = led.write_failure_reports();
                        }
                        self.egress.enqueue_bbr_state(&self.cache);
                        self.cache.flush().await?;
                        return Err(err.clone());
                    }

                    let payload = match outcome {
                        Ok(Some((record, _jpeg, Some(rgb), from_cache))) => {
                            SourcePayload::Ready(Some(DecodedSourceTile {
                                record,
                                rgb,
                                from_cache,
                            }))
                        }
                        Ok(_) => SourcePayload::Ready(None),
                        Err(err) => SourcePayload::Failed(err),
                    };

                    let dependents = if let Some(entry) = source_states.get_mut(&sid) {
                        entry.payload = payload;
                        std::mem::take(&mut entry.dependents)
                    } else {
                        Vec::new()
                    };

                    for prep_idx in dependents {
                        let ready = if let Some(rem) = active_tasks.get_mut(&prep_idx) {
                            *rem = rem.saturating_sub(1);
                            *rem == 0
                        } else {
                            false
                        };
                        if ready {
                            active_tasks.remove(&prep_idx);
                            dispatch_ready_geotiff(
                                prep_idx,
                                &mut source_states,
                                &mut writer_join_set,
                            );
                            admit_next_tasks(
                                &mut pending_tasks,
                                &mut active_tasks,
                                &mut source_states,
                                &mut fetch_queue,
                                &mut writer_join_set,
                            );
                            while fetch_join_set.len() < max_in_flight {
                                let Some(next_sid) = fetch_queue.pop_front() else {
                                    break;
                                };
                                spawn_fetch(&mut fetch_join_set, next_sid);
                            }
                        }
                    }
                }
                Some(joined) = writer_join_set.join_next(), if !writer_join_set.is_empty() => {
                    let (task_idx, outcome) = joined.map_err(|e| {
                        GehiError::io(format!("Batch GeoTIFF finalize task panicked: {e}"))
                    })?;
                    let task = &tasks[task_idx];
                    match outcome {
                        Ok(report) => {
                            completed_tasks += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: task.id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: task.out_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: Some(report.provenance.clone()),
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchTaskResult {
                                id: task.id.clone(),
                                out_path: task.out_path.clone(),
                                report: Some(report),
                                error: None,
                            });
                        }
                        Err(err) => {
                            failed_tasks += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: task.id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: task.out_path.clone(),
                                    error_code: Some(err.code),
                                    error_message: Some(err.message.clone()),
                                    retryable: err.retryable,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchTaskResult {
                                id: task.id.clone(),
                                out_path: task.out_path.clone(),
                                report: None,
                                error: Some(err),
                            });
                        }
                    }

                    emit_progress(
                        progress.as_ref(),
                        ProgressPhase::WritingRaster,
                        completed_tasks + failed_tasks,
                        total_runnable,
                        failed_tasks,
                        batch_telemetry.cached_tiles(),
                        batch_telemetry.bytes_downloaded(),
                        format!(
                            "Completed {}/{} batch tasks ({} failed)",
                            completed_tasks + failed_tasks,
                            total_runnable,
                            failed_tasks
                        ),
                    );
                }
            }
        }

        // Huge single-task fallback: stream O(width) directly via `download_geotiff`.
        for prep_idx in huge_tasks {
            check_cancelled(cancel.as_ref())?;
            let prep = &prepared_tasks[prep_idx];
            let task = &tasks[prep.task_idx];
            match self
                .download_geotiff(
                    &task.aoi,
                    task.zoom,
                    &task.out_path,
                    &task.options,
                    cancel.clone(),
                    progress.clone(),
                )
                .await
            {
                Ok(report) => {
                    completed_tasks += 1;
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Done,
                            out_path: task.out_path.clone(),
                            error_code: None,
                            error_message: None,
                            retryable: false,
                            provenance: Some(report.provenance.clone()),
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[prep.task_idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: Some(report),
                        error: None,
                    });
                }
                Err(err) if err.code == ErrorCode::Cancelled => {
                    if let Some(ref led) = ledger {
                        let _ = led.write_failure_reports();
                    }
                    self.egress.enqueue_bbr_state(&self.cache);
                    self.cache.flush().await?;
                    return Err(err);
                }
                Err(err) => {
                    failed_tasks += 1;
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: task.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[prep.task_idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(err),
                    });
                }
            }

            emit_progress(
                progress.as_ref(),
                ProgressPhase::WritingRaster,
                completed_tasks + failed_tasks,
                total_runnable,
                failed_tasks,
                batch_telemetry.cached_tiles(),
                batch_telemetry.bytes_downloaded(),
                format!(
                    "Completed {}/{} batch tasks ({} failed)",
                    completed_tasks + failed_tasks,
                    total_runnable,
                    failed_tasks
                ),
            );
        }

        if let Some(ref led) = ledger {
            led.write_failure_reports()?;
        }

        self.egress.enqueue_bbr_state(&self.cache);
        self.cache.flush().await?;

        emit_progress(
            progress.as_ref(),
            ProgressPhase::Completed,
            total_runnable,
            total_runnable,
            failed_tasks,
            0,
            0,
            format!("Batch finished: {completed_tasks} succeeded, {failed_tasks} failed"),
        );

        Ok(results
            .into_iter()
            .map(|r| r.expect("every batch task populated"))
            .collect())
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_streaming_task_geotiff(
    task: &BatchDownloadTask,
    grid: RasterGridSpec,
    plans: &[TilePlan],
    plan_sids: &[Option<usize>],
    task_tiles: &HashMap<usize, Option<DecodedSourceTile>>,
    dbroot: &crate::proto::DbRoot,
    gdalwarp_bin: Option<&Path>,
    max_raster_bytes: u64,
    started: Instant,
) -> Result<DownloadReport> {
    let opts = &task.options;
    let total_tiles = plans.len();
    let resolved_tiles = plans.iter().filter(|p| p.record.is_some()).count();
    let fallback_zoom_tiles = plans
        .iter()
        .filter(|p| p.record.is_some() && p.is_fallback_zoom)
        .count();

    let mut unique_urls_set: HashSet<String> = HashSet::new();
    for p in plans {
        if let Some(ref url) = p.url {
            unique_urls_set.insert(url.clone());
        }
    }
    let unique_urls = unique_urls_set.len();
    let dedup_saved = resolved_tiles.saturating_sub(unique_urls);

    let mut plans_by_row: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, plan) in plans.iter().enumerate() {
        plans_by_row
            .entry(plan.target_tile.row)
            .or_default()
            .push(idx);
    }

    let writer_opts = GeoTiffWriterOptions {
        compression: opts.compression,
        alpha: opts.alpha,
        bigtiff: opts.bigtiff,
        world_file: opts.world_file,
    };
    let mut writer = StreamingGeoTiffWriter::create(&task.out_path, grid, writer_opts)?;
    let bands = writer.bands();
    let clip_aoi = if opts.clip_to_aoi && matches!(task.aoi, Aoi::Geometry { .. }) {
        Some(&task.aoi)
    } else {
        None
    };

    let mut preview_acc = match opts.preview_png.as_ref() {
        Some(_) => Some(PreviewAccumulator::new(
            grid,
            bands,
            opts.preview_max_edge,
            max_raster_bytes,
        )?),
        None => None,
    };

    let mut seen_target_plans: HashSet<usize> = HashSet::with_capacity(total_tiles);
    let mut seen_fetched_sids: HashSet<usize> = HashSet::new();
    let mut actual_date_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut used_providers: BTreeMap<u32, String> = BTreeMap::new();
    let mut exact_date_tiles = 0usize;
    let mut runtime_missing_tiles = total_tiles.saturating_sub(resolved_tiles);
    let mut downloaded_tiles = 0usize;

    for stripe_row in 0..grid.tiles_down() {
        let mut cropped_tiles: Vec<(KeyholeTile, Arc<RgbTile>)> = Vec::new();
        if let Some((row_min, row_max)) = grid.stripe_keyhole_row_range(stripe_row) {
            for row in row_min..=row_max {
                let Some(indices) = plans_by_row.get(&row) else {
                    continue;
                };
                for &plan_idx in indices {
                    let plan = &plans[plan_idx];
                    let Some(ref got_tile) = plan.got_tile else {
                        continue;
                    };
                    let Some(sid) = plan_sids[plan_idx] else {
                        continue;
                    };
                    let first_visit = seen_target_plans.insert(plan_idx);

                    match task_tiles.get(&sid).and_then(|opt| opt.as_ref()) {
                        Some(decoded) => {
                            if seen_fetched_sids.insert(sid) && !decoded.from_cache {
                                downloaded_tiles += 1;
                            }
                            if first_visit {
                                let iso = decoded.record.packed_date.to_iso();
                                *actual_date_counts.entry(iso).or_insert(0) += 1;
                                if opts
                                    .target_date
                                    .is_none_or(|td| td == decoded.record.packed_date)
                                {
                                    exact_date_tiles += 1;
                                }
                                if decoded.record.provider != 0
                                    && let Some(copy) =
                                        dbroot.providers.get(&decoded.record.provider)
                                {
                                    used_providers
                                        .entry(decoded.record.provider)
                                        .or_insert_with(|| copy.clone());
                                }
                            }
                            let rgb = if got_tile.level < plan.target_tile.level {
                                Arc::new(crop_and_upscale_parent(
                                    decoded.rgb.as_slice(),
                                    got_tile,
                                    &plan.target_tile,
                                    opts.resample_mode,
                                )?)
                            } else {
                                Arc::clone(&decoded.rgb)
                            };
                            cropped_tiles.push((plan.target_tile.clone(), rgb));
                        }
                        None => {
                            if first_visit {
                                runtime_missing_tiles += 1;
                            }
                        }
                    }
                }
            }
        }

        let tile_refs: Vec<(KeyholeTile, &RgbTile)> = cropped_tiles
            .iter()
            .map(|(t, rgb)| (t.clone(), rgb.as_ref()))
            .collect();
        writer.write_stripe_from_tiles(stripe_row, &tile_refs, clip_aoi)?;
        if let Some(ref mut acc) = preview_acc {
            acc.ingest_stripe(stripe_row, &tile_refs, clip_aoi);
        }
    }

    let write_report = writer.finish_with_overwrite(opts.overwrite)?;

    let mut final_crs = write_report.crs.clone();
    let mut final_width = write_report.width;
    let mut final_height = write_report.height;
    let mut final_geotransform = write_report.geotransform;
    let mut final_bounds = grid.bounds();
    let mut final_bytes = write_report.bytes_written;
    let mut world_file_path = write_report.world_file_path;
    let mut effective_compression = opts.compression.as_str().to_owned();
    let grid_snapped_to_tiles = false;

    if let Some(ref target_crs) = opts.target_crs {
        let trimmed = target_crs.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("EPSG:4326") {
            reproject_with_gdalwarp(&task.out_path, &task.out_path, trimmed, gdalwarp_bin)?;
            let meta = inspect_geotiff_metadata(&task.out_path, gdalwarp_bin)?;
            if opts.world_file {
                world_file_path = Some(write_world_file_from_geotransform(
                    &task.out_path,
                    &meta.geotransform,
                    true,
                )?);
            }
            final_crs = trimmed.to_owned();
            final_width = meta.width;
            final_height = meta.height;
            final_geotransform = meta.geotransform;
            final_bounds = meta.bounds;
            final_bytes = std::fs::metadata(&task.out_path)
                .map(|m| m.len())
                .unwrap_or(final_bytes);
            effective_compression = "deflate".to_owned();
        }
    }

    let preview_png_path =
        if let (Some(preview_path), Some(acc)) = (opts.preview_png.as_ref(), preview_acc) {
            write_preview_png_with_overwrite(
                preview_path,
                &acc.data,
                acc.width,
                acc.height,
                acc.bands,
                opts.preview_max_edge.max(1),
                opts.overwrite,
            )?;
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
    let cached_tiles = fetched_or_resolved.saturating_sub(downloaded_tiles);
    let actual_dates: Vec<String> = actual_date_counts.keys().cloned().collect();

    let provenance = ProvenanceReport {
        tool: "gehi".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at_utc: Utc::now().to_rfc3339(),
        dbroot_id: dbroot.root_id.clone(),
        quadtree_version: dbroot.quadtree_version,
        zoom: task.zoom,
        target_date: opts.target_date.map(PackedDate::to_iso),
        match_policy: opts.match_policy,
        bounds: final_bounds,
        crs: final_crs.clone(),
        geotransform: final_geotransform,
        width: final_width,
        height: final_height,
        bands: write_report.bands,
        total_tiles,
        downloaded_tiles,
        cached_tiles,
        missing_tiles: runtime_missing_tiles,
        fallback_zoom_tiles,
        unique_urls,
        dedup_saved,
        exact_date_ratio,
        actual_date_counts,
        providers: used_providers,
        effective_compression: effective_compression.clone(),
        grid_snapped_to_tiles,
    };

    let provenance_path = if opts.write_provenance || opts.provenance_path.is_some() {
        let dest = opts
            .provenance_path
            .clone()
            .unwrap_or_else(|| task.out_path.with_extension("provenance.json"));
        write_json_atomic(&dest, &provenance, opts.overwrite)?;
        Some(dest)
    } else {
        None
    };

    Ok(DownloadReport {
        out_path: task.out_path.clone(),
        crs: final_crs,
        width: final_width,
        height: final_height,
        bands: write_report.bands,
        bytes_written: final_bytes,
        geotransform: final_geotransform,
        bounds: final_bounds,
        total_tiles,
        resolved_tiles,
        downloaded_tiles,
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
        effective_compression,
        grid_snapped_to_tiles,
    })
}
