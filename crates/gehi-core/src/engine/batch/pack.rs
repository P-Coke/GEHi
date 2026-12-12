use super::{
    BatchGpkgGroup, BatchGpkgTaskResult, BatchMbtilesTaskResult, BatchOptions,
    GpkgStreamingLayerPayload, JobLedger, JobLedgerEntry, MAX_CONCURRENT_WRITERS,
    MbtilesStreamingXyzPayload, TaskLedgerStatus, normalize_path_key,
    validate_no_duplicate_batch_outputs,
};
use crate::bfs::fetch_packets_bfs;
use crate::engine::GehiEngine;
use crate::engine::config::DateMatchPolicy;
use crate::engine::download::emit_progress;
use crate::engine::resolve::{
    check_cancelled, fetch_candidate_chain, is_cancelled, source_fetch_key,
    validate_fallback_levels,
};
use crate::engine::types::{
    BatchDownloadTask, FetchedSourcePayload, JobTelemetry, ProgressCallback, ProgressPhase,
    TilePlan,
};
use crate::error::{ErrorCode, GehiError, Result};
use crate::export::{
    GpkgRasterWriter, GpkgTileCrs, GpkgWriteReport, MbtilesOptions, MbtilesWriteReport,
    MbtilesWriter, keyhole_row_to_gpkg_row,
};
use crate::proto::DatedTileRecord;
use crate::provider::{WAYBACK_MAX_ZOOM, WaybackTile, aoi_to_xyz_tiles};
use crate::raster::{RgbTile, TILE_SIZE, encode_rgba_png, render_xyz_rgba, xyz_tile_bounds};
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

impl GehiEngine {
    /// Executes a batch of lossless GeoPackage (`.gpkg`) pack groups using the **Global Flattened
    /// Batch Scheduler** with persistent [`JobLedger`] (`job_state.jsonl`, `failed_tasks.jsonl`,
    /// `failed_tasks.csv`) and one-click resume:
    /// - Phase 1: ONE Joint BFS `qp-*` packet pass across ALL runnable groups & layers.
    /// - Phase 2: Flattened concurrent raw-JPEG fetch waves (zero JPEG decode, deduplicated URLs)
    ///   with parallel SQLite `.gpkg` finalization and per-group ledger recording.
    pub async fn download_batch_gpkg(
        &self,
        groups: Vec<BatchGpkgGroup>,
        batch_opts: &BatchOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchGpkgTaskResult>> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        check_cancelled(cancel.as_ref())?;

        // Validate no duplicate output .gpkg paths.
        {
            let mut seen: HashMap<String, &str> = HashMap::with_capacity(groups.len());
            for g in &groups {
                let key = normalize_path_key(&g.out_path);
                if let Some(prev_id) = seen.insert(key, g.id.as_str()) {
                    return Err(GehiError::invalid_input(format!(
                        "Duplicate GeoPackage output path '{}' shared by groups '{}' and '{}'",
                        g.out_path.display(),
                        prev_id,
                        g.id
                    )));
                }
            }
        }

        let mut ledger = match batch_opts.job_dir.as_ref() {
            Some(dir) => Some(JobLedger::open(dir)?),
            None => None,
        };

        let group_count = groups.len();
        let mut results: Vec<Option<BatchGpkgTaskResult>> = vec![None; group_count];

        struct PreValidatedGroup {
            group_idx: usize,
            layer_tiles: Vec<Vec<KeyholeTile>>,
        }
        struct PreparedGpkgLayer {
            layer_name: String,
            zoom: u8,
            plans: Vec<TilePlan>,
            plan_source_keys: Vec<Option<String>>,
        }
        struct PreparedGpkgGroup {
            group_idx: usize,
            layers: Vec<PreparedGpkgLayer>,
            unique_source_keys: Vec<String>,
        }

        let mut pre_validated: Vec<PreValidatedGroup> = Vec::new();

        for (idx, group) in groups.iter().enumerate() {
            if let Some(ref led) = ledger
                && let Some(prev) = led.get(&group.id)
            {
                if prev.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&group.out_path).is_ok_and(|m| m.len() > 0)
                {
                    results[idx] = Some(BatchGpkgTaskResult {
                        id: group.id.clone(),
                        out_path: group.out_path.clone(),
                        report: None,
                        error: None,
                    });
                    continue;
                }
                if batch_opts.retry_only_retryable
                    && prev.status == TaskLedgerStatus::Failed
                    && !prev.retryable
                {
                    results[idx] = Some(BatchGpkgTaskResult {
                        id: group.id.clone(),
                        out_path: group.out_path.clone(),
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
                    task_id: group.id.clone(),
                    status: TaskLedgerStatus::Pending,
                    out_path: group.out_path.clone(),
                    error_code: None,
                    error_message: None,
                    retryable: true,
                    provenance: None,
                    updated_at_utc: Utc::now().to_rfc3339(),
                })?;
            }

            let validation = (|| -> Result<Vec<Vec<KeyholeTile>>> {
                if !group.overwrite && group.out_path.exists() {
                    return Err(GehiError::io(format!(
                        "Refusing to overwrite existing output file '{}'",
                        group.out_path.display()
                    )));
                }
                if group.layers.is_empty() {
                    return Err(GehiError::invalid_input(format!(
                        "GeoPackage group '{}' has zero layers",
                        group.id
                    )));
                }
                let mut all_layer_tiles = Vec::with_capacity(group.layers.len());
                for layer in &group.layers {
                    validate_fallback_levels(layer.resolve_opts.fallback_levels)?;
                    let tiles = self.enumerate_tiles_with_budget(
                        &layer.aoi,
                        layer.zoom,
                        layer.resolve_opts.max_tiles,
                        layer.force_no_limit,
                    )?;
                    all_layer_tiles.push(tiles);
                }
                Ok(all_layer_tiles)
            })();

            match validation {
                Ok(layer_tiles) => {
                    pre_validated.push(PreValidatedGroup {
                        group_idx: idx,
                        layer_tiles,
                    });
                }
                Err(err) => {
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: group.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: group.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[idx] = Some(BatchGpkgTaskResult {
                        id: group.id.clone(),
                        out_path: group.out_path.clone(),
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
                .map(|r| r.expect("every gpkg group populated"))
                .collect());
        }

        // Phase 1: ONE Joint BFS `qp-*` pass across ALL runnable GPKG groups & layers!
        emit_progress(
            progress.as_ref(),
            ProgressPhase::DbRoot,
            0,
            pre_validated.len(),
            0,
            0,
            0,
            "Loading dbRoot.v5 for GPKG batch",
        );
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel.as_ref())?;

        let mut all_unique_tiles_set: HashSet<String> = HashSet::new();
        let mut all_unique_tiles: Vec<KeyholeTile> = Vec::new();
        let mut max_fallback: u8 = 0;

        for pv in &pre_validated {
            let group = &groups[pv.group_idx];
            for (layer, tiles) in group.layers.iter().zip(&pv.layer_tiles) {
                max_fallback = max_fallback.max(layer.resolve_opts.fallback_levels);
                for t in tiles {
                    if all_unique_tiles_set.insert(t.path.clone()) {
                        all_unique_tiles.push(t.clone());
                    }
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
                "Joint BFS packet resolution across {} GPKG groups ({} unique tiles)",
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

        let mut prepared_groups: Vec<PreparedGpkgGroup> = Vec::with_capacity(pre_validated.len());
        for pv in pre_validated {
            let group = &groups[pv.group_idx];
            let mut seen_keys: HashSet<String> = HashSet::new();
            let mut unique_source_keys: Vec<String> = Vec::new();
            let mut prep_layers: Vec<PreparedGpkgLayer> = Vec::with_capacity(group.layers.len());

            for (layer, tiles) in group.layers.iter().zip(pv.layer_tiles) {
                let plans = self
                    .resolve_tiles_from_tree(
                        &loaded.parsed,
                        &joint_tree,
                        &tiles,
                        layer.resolve_opts.target_date,
                        layer.resolve_opts.match_policy,
                        layer.resolve_opts.max_date_diff_days,
                        layer.resolve_opts.fallback_levels,
                        false,
                    )
                    .await?;
                let mut plan_source_keys: Vec<Option<String>> = vec![None; plans.len()];
                for (p_idx, p) in plans.iter().enumerate() {
                    if let Some(ref got) = p.got_tile
                        && !p.candidates.is_empty()
                    {
                        let key = source_fetch_key(&got.path, &p.candidates);
                        if seen_keys.insert(key.clone()) {
                            unique_source_keys.push(key.clone());
                        }
                        plan_source_keys[p_idx] = Some(key);
                    }
                }
                prep_layers.push(PreparedGpkgLayer {
                    layer_name: layer.layer_name.clone(),
                    zoom: layer.zoom,
                    plans,
                    plan_source_keys,
                });
            }

            prepared_groups.push(PreparedGpkgGroup {
                group_idx: pv.group_idx,
                layers: prep_layers,
                unique_source_keys,
            });
        }

        // Phase 2: Streaming Per-Feature Ready Flush!
        // Tiles arrive from ONE global flattened concurrent fetch stream; the instant a feature's
        // remaining tile count hits 0, its layers are extracted via zero-copy `Arc::clone`,
        // `tile_refcount` is decremented (evicting tiles as soon as refcount == 0), and its
        // `.gpkg` write is dispatched to a bounded `spawn_blocking` writer pool while HTTP
        // downloads continue at full speed for remaining features.
        let mut global_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut source_index: HashMap<String, usize> = HashMap::new();
        let mut source_consumers: Vec<Vec<usize>> = Vec::new();
        let mut tile_refcount: Vec<usize> = Vec::new();
        let mut feature_unique_sids: Vec<Vec<usize>> = Vec::with_capacity(prepared_groups.len());
        let mut remaining_tiles_by_feature: Vec<usize> = Vec::with_capacity(prepared_groups.len());

        for (prep_idx, prep) in prepared_groups.iter().enumerate() {
            let mut sids_for_feature: Vec<usize> =
                Vec::with_capacity(prep.unique_source_keys.len());
            let mut seen_sids: HashSet<usize> =
                HashSet::with_capacity(prep.unique_source_keys.len());

            for layer in &prep.layers {
                for (p_idx, plan) in layer.plans.iter().enumerate() {
                    let Some(ref key) = layer.plan_source_keys[p_idx] else {
                        continue;
                    };
                    let sid = if let Some(&existing) = source_index.get(key) {
                        existing
                    } else if let Some(ref got) = plan.got_tile {
                        let new_sid = global_sources.len();
                        source_index.insert(key.clone(), new_sid);
                        global_sources.push((got.path.clone(), plan.candidates.clone()));
                        source_consumers.push(Vec::new());
                        tile_refcount.push(0);
                        new_sid
                    } else {
                        continue;
                    };

                    if seen_sids.insert(sid) {
                        sids_for_feature.push(sid);
                        source_consumers[sid].push(prep_idx);
                        tile_refcount[sid] += 1;
                    }
                }
            }

            remaining_tiles_by_feature.push(sids_for_feature.len());
            feature_unique_sids.push(sids_for_feature);
        }

        let max_in_flight = self.max_tile_in_flight();
        let max_queued_writers = batch_opts
            .max_active_tasks
            .clamp(MAX_CONCURRENT_WRITERS, 32);
        let writer_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WRITERS));
        let wave_telemetry = Arc::new(JobTelemetry::default());

        let mut fetched_tiles: HashMap<usize, Result<Option<Arc<Vec<u8>>>>> = HashMap::new();
        let mut fetch_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> = JoinSet::new();
        let mut writer_set: JoinSet<(usize, Result<GpkgWriteReport>)> = JoinSet::new();
        let mut next_source_idx = 0usize;
        let mut completed_groups = 0usize;
        let mut failed_groups = 0usize;
        let total_runnable = prepared_groups.len();

        let dispatch_ready_gpkg =
            |prep_idx: usize,
             tile_refcount: &mut [usize],
             fetched_tiles: &mut HashMap<usize, Result<Option<Arc<Vec<u8>>>>>,
             writer_set: &mut JoinSet<(usize, Result<GpkgWriteReport>)>| {
                let prep = &prepared_groups[prep_idx];
                let group_idx = prep.group_idx;

                let mut fetch_err: Option<GehiError> = None;
                for &sid in &feature_unique_sids[prep_idx] {
                    if let Some(Err(err)) = fetched_tiles.get(&sid) {
                        fetch_err = Some(err.clone());
                        break;
                    }
                }

                let layers_payload: Vec<GpkgStreamingLayerPayload> = if fetch_err.is_none() {
                    prep.layers
                        .iter()
                        .map(|l| {
                            let mut items = Vec::with_capacity(l.plans.len());
                            for (p, key_opt) in l.plans.iter().zip(&l.plan_source_keys) {
                                let Some(key) = key_opt else {
                                    continue;
                                };
                                if let Some(&sid) = source_index.get(key)
                                    && let Some(Ok(Some(jpeg))) = fetched_tiles.get(&sid)
                                {
                                    items.push((
                                        p.target_tile.col,
                                        p.target_tile.row,
                                        Arc::clone(jpeg),
                                    ));
                                }
                            }
                            (l.layer_name.clone(), l.zoom, items)
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                // Decrement refcounts and drop tile bytes immediately when no remaining feature needs them.
                for &sid in &feature_unique_sids[prep_idx] {
                    tile_refcount[sid] = tile_refcount[sid].saturating_sub(1);
                    if tile_refcount[sid] == 0 {
                        fetched_tiles.remove(&sid);
                    }
                }

                if let Some(err) = fetch_err {
                    writer_set.spawn(async move { (group_idx, Err(err)) });
                    return;
                }

                let out_path = groups[group_idx].out_path.clone();
                let overwrite = groups[group_idx].overwrite;
                let sem = Arc::clone(&writer_sem);
                writer_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.expect("writer semaphore closed");
                    let res = tokio::task::spawn_blocking(move || {
                        finalize_streaming_group_gpkg(&out_path, overwrite, &layers_payload)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(GehiError::io(format!(
                            "Batch GPKG finalize task panicked: {e}"
                        )))
                    });
                    (group_idx, res)
                });
            };

        // Immediately dispatch any features with 0 required tiles (e.g. all missing).
        for (prep_idx, &remaining) in remaining_tiles_by_feature.iter().enumerate() {
            if remaining == 0 {
                dispatch_ready_gpkg(
                    prep_idx,
                    &mut tile_refcount,
                    &mut fetched_tiles,
                    &mut writer_set,
                );
            }
        }

        let spawn_fetch = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                           sid: usize| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = Arc::clone(&wave_telemetry);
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
                    false,
                )
                .await;
                (sid, res)
            });
        };

        while !fetch_set.is_empty()
            || !writer_set.is_empty()
            || next_source_idx < global_sources.len()
        {
            if is_cancelled(cancel.as_ref()) {
                fetch_set.abort_all();
                writer_set.abort_all();
                if let Some(ref led) = ledger {
                    let _ = led.write_failure_reports();
                }
                self.egress.enqueue_bbr_state(&self.cache);
                self.cache.flush().await?;
                return Err(GehiError::cancelled("Batch download cancelled"));
            }

            while next_source_idx < global_sources.len()
                && fetch_set.len() < max_in_flight
                && writer_set.len() < max_queued_writers
            {
                spawn_fetch(&mut fetch_set, next_source_idx);
                next_source_idx += 1;
            }

            tokio::select! {
                Some(joined) = fetch_set.join_next(), if !fetch_set.is_empty() => {
                    let (sid, outcome) = joined.map_err(|e| {
                        GehiError::network(format!("GPKG streaming fetch task join failure: {e}"))
                    })?;
                    if let Err(ref err) = outcome
                        && err.code == ErrorCode::Cancelled
                    {
                        fetch_set.abort_all();
                        writer_set.abort_all();
                        if let Some(ref led) = ledger {
                            let _ = led.write_failure_reports();
                        }
                        self.egress.enqueue_bbr_state(&self.cache);
                        self.cache.flush().await?;
                        return Err(err.clone());
                    }

                    let tile_bytes: Result<Option<Arc<Vec<u8>>>> =
                        outcome.map(|opt| opt.map(|(_rec, jpeg, _rgb, _cached)| jpeg));
                    if tile_refcount[sid] > 0 {
                        fetched_tiles.insert(sid, tile_bytes);
                    }

                    for &prep_idx in &source_consumers[sid] {
                        remaining_tiles_by_feature[prep_idx] =
                            remaining_tiles_by_feature[prep_idx].saturating_sub(1);
                        if remaining_tiles_by_feature[prep_idx] == 0 {
                            dispatch_ready_gpkg(
                                prep_idx,
                                &mut tile_refcount,
                                &mut fetched_tiles,
                                &mut writer_set,
                            );
                        }
                    }
                }
                Some(joined) = writer_set.join_next(), if !writer_set.is_empty() => {
                    let (group_idx, outcome) = joined.map_err(|e| {
                        GehiError::io(format!("Batch GPKG finalize task panicked: {e}"))
                    })?;
                    let group = &groups[group_idx];
                    match outcome {
                        Ok(report) => {
                            completed_groups += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: group.id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: group.out_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[group_idx] = Some(BatchGpkgTaskResult {
                                id: group.id.clone(),
                                out_path: group.out_path.clone(),
                                report: Some(report),
                                error: None,
                            });
                        }
                        Err(err) => {
                            failed_groups += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: group.id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: group.out_path.clone(),
                                    error_code: Some(err.code),
                                    error_message: Some(err.message.clone()),
                                    retryable: err.retryable,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[group_idx] = Some(BatchGpkgTaskResult {
                                id: group.id.clone(),
                                out_path: group.out_path.clone(),
                                report: None,
                                error: Some(err),
                            });
                        }
                    }

                    emit_progress(
                        progress.as_ref(),
                        ProgressPhase::WritingRaster,
                        completed_groups + failed_groups,
                        total_runnable,
                        failed_groups,
                        wave_telemetry.cached_tiles(),
                        wave_telemetry.bytes_downloaded(),
                        format!(
                            "Packed {}/{} GPKG groups ({} failed)",
                            completed_groups + failed_groups,
                            total_runnable,
                            failed_groups
                        ),
                    );
                }
            }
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
            failed_groups,
            0,
            0,
            format!("GPKG batch finished: {completed_groups} succeeded, {failed_groups} failed"),
        );

        Ok(results
            .into_iter()
            .map(|r| r.expect("every gpkg group populated"))
            .collect())
    }

    /// Executes a batch of MBTiles 1.3 (`.mbtiles`) pack tasks using the **Global Flattened Batch
    /// Scheduler** with persistent [`JobLedger`] (`job_state.jsonl`, `failed_tasks.jsonl`,
    /// `failed_tasks.csv`) and one-click resume:
    /// - Phase 1: ONE Joint BFS `qp-*` pass across all Keyhole tiles backing all runnable XYZ tiles.
    /// - Phase 2: Flattened concurrent tile fetch + decode waves across active tasks with parallel
    ///   Web Mercator XYZ PNG rendering and SQLite `.mbtiles` writing.
    pub async fn download_batch_mbtiles(
        &self,
        tasks: Vec<BatchDownloadTask>,
        batch_opts: &BatchOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchMbtilesTaskResult>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        check_cancelled(cancel.as_ref())?;
        validate_no_duplicate_batch_outputs(&tasks)?;

        let mut ledger = match batch_opts.job_dir.as_ref() {
            Some(dir) => Some(JobLedger::open(dir)?),
            None => None,
        };

        let task_count = tasks.len();
        let mut results: Vec<Option<BatchMbtilesTaskResult>> = vec![None; task_count];

        struct PreValidatedMbtiles {
            task_idx: usize,
            zoom: u8,
            target_date: PackedDate,
            match_policy: DateMatchPolicy,
            xyz_tiles: Vec<(WaybackTile, Vec<KeyholeTile>)>,
        }
        struct PreparedXyzEntry {
            tile: WaybackTile,
            plans: Vec<TilePlan>,
            plan_source_keys: Vec<Option<String>>,
        }
        struct PreparedMbtilesTask {
            task_idx: usize,
            zoom: u8,
            xyz_entries: Vec<PreparedXyzEntry>,
            unique_source_keys: Vec<String>,
        }

        let mut pre_validated: Vec<PreValidatedMbtiles> = Vec::new();
        let latest_sentinel = PackedDate::parse_iso("2099-12-31")?;

        for (idx, task) in tasks.iter().enumerate() {
            if let Some(ref led) = ledger
                && let Some(prev) = led.get(&task.id)
            {
                if prev.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
                {
                    results[idx] = Some(BatchMbtilesTaskResult {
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
                    results[idx] = Some(BatchMbtilesTaskResult {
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

            let zoom = task.zoom.min(WAYBACK_MAX_ZOOM);
            let validation = (|| -> Result<Vec<(WaybackTile, Vec<KeyholeTile>)>> {
                if !task.options.overwrite && task.out_path.exists() {
                    return Err(GehiError::io(format!(
                        "Refusing to overwrite existing output file '{}'",
                        task.out_path.display()
                    )));
                }
                let xyz_tiles = aoi_to_xyz_tiles(&task.aoi, zoom)?;
                if xyz_tiles.is_empty() {
                    return Err(GehiError::no_data(format!(
                        "AOI produced zero Web Mercator XYZ tiles at zoom {zoom}"
                    )));
                }
                if !task.options.force_no_limit
                    && let Some(limit) = task.options.max_tiles
                    && xyz_tiles.len() > limit
                {
                    return Err(GehiError::budget_exceeded(format!(
                        "AOI requires {} XYZ tiles at zoom {zoom}, exceeding max_tiles ({limit})",
                        xyz_tiles.len()
                    )));
                }
                let mut pairs = Vec::with_capacity(xyz_tiles.len());
                for t in xyz_tiles {
                    let b = xyz_tile_bounds(t.z, t.x, t.y)?;
                    let kh_tiles = Aoi::from_bbox(b).tiles_for_zoom(t.z)?;
                    pairs.push((t, kh_tiles));
                }
                Ok(pairs)
            })();

            match validation {
                Ok(xyz_tiles) => {
                    let (target_date, match_policy) = match task.options.target_date {
                        Some(d) => (d, task.options.match_policy),
                        None => (latest_sentinel, DateMatchPolicy::OnOrBefore),
                    };
                    pre_validated.push(PreValidatedMbtiles {
                        task_idx: idx,
                        zoom,
                        target_date,
                        match_policy,
                        xyz_tiles,
                    });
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
                    results[idx] = Some(BatchMbtilesTaskResult {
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
                .map(|r| r.expect("every mbtiles task populated"))
                .collect());
        }

        // Phase 1: ONE Joint BFS `qp-*` pass across all Keyhole tiles backing all runnable XYZ tiles.
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel.as_ref())?;

        let mut all_unique_tiles_set: HashSet<String> = HashSet::new();
        let mut all_unique_tiles: Vec<KeyholeTile> = Vec::new();
        let xyz_fallback: u8 = 4;

        for pv in &pre_validated {
            for (_, kh_tiles) in &pv.xyz_tiles {
                for t in kh_tiles {
                    if all_unique_tiles_set.insert(t.path.clone()) {
                        all_unique_tiles.push(t.clone());
                    }
                }
            }
        }

        let joint_tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &all_unique_tiles,
            xyz_fallback,
            cancel.as_ref(),
        )
        .await?;
        check_cancelled(cancel.as_ref())?;

        let mut prepared_tasks: Vec<PreparedMbtilesTask> = Vec::with_capacity(pre_validated.len());
        for pv in pre_validated {
            let mut seen_keys: HashSet<String> = HashSet::new();
            let mut unique_source_keys: Vec<String> = Vec::new();
            let mut xyz_entries: Vec<PreparedXyzEntry> = Vec::with_capacity(pv.xyz_tiles.len());

            for (tile, kh_tiles) in pv.xyz_tiles {
                let plans = self
                    .resolve_tiles_from_tree(
                        &loaded.parsed,
                        &joint_tree,
                        &kh_tiles,
                        Some(pv.target_date),
                        pv.match_policy,
                        None,
                        xyz_fallback,
                        false,
                    )
                    .await?;
                let mut plan_source_keys: Vec<Option<String>> = vec![None; plans.len()];
                for (p_idx, p) in plans.iter().enumerate() {
                    if let Some(ref got) = p.got_tile
                        && !p.candidates.is_empty()
                    {
                        let key = source_fetch_key(&got.path, &p.candidates);
                        if seen_keys.insert(key.clone()) {
                            unique_source_keys.push(key.clone());
                        }
                        plan_source_keys[p_idx] = Some(key);
                    }
                }
                xyz_entries.push(PreparedXyzEntry {
                    tile,
                    plans,
                    plan_source_keys,
                });
            }

            prepared_tasks.push(PreparedMbtilesTask {
                task_idx: pv.task_idx,
                zoom: pv.zoom,
                xyz_entries,
                unique_source_keys,
            });
        }

        // Phase 2: Streaming Per-Feature Ready Flush for MBTiles!
        // Tiles arrive from ONE global flattened concurrent fetch + decode stream; the instant
        // a feature's remaining tile count hits 0, its decoded `Arc<RgbTile>` payloads are
        // extracted via zero-copy `Arc::clone`, `tile_refcount` is decremented (dropping tiles
        // immediately when refcount == 0), and PNG rendering + `.mbtiles` writing is dispatched
        // to a bounded `spawn_blocking` writer pool while HTTP downloads continue at full speed.
        let mut global_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut source_index: HashMap<String, usize> = HashMap::new();
        let mut source_consumers: Vec<Vec<usize>> = Vec::new();
        let mut tile_refcount: Vec<usize> = Vec::new();
        let mut feature_unique_sids: Vec<Vec<usize>> = Vec::with_capacity(prepared_tasks.len());
        let mut remaining_tiles_by_feature: Vec<usize> = Vec::with_capacity(prepared_tasks.len());

        for (prep_idx, prep) in prepared_tasks.iter().enumerate() {
            let mut sids_for_feature: Vec<usize> =
                Vec::with_capacity(prep.unique_source_keys.len());
            let mut seen_sids: HashSet<usize> =
                HashSet::with_capacity(prep.unique_source_keys.len());

            for entry in &prep.xyz_entries {
                for (p_idx, plan) in entry.plans.iter().enumerate() {
                    let Some(ref key) = entry.plan_source_keys[p_idx] else {
                        continue;
                    };
                    let sid = if let Some(&existing) = source_index.get(key) {
                        existing
                    } else if let Some(ref got) = plan.got_tile {
                        let new_sid = global_sources.len();
                        source_index.insert(key.clone(), new_sid);
                        global_sources.push((got.path.clone(), plan.candidates.clone()));
                        source_consumers.push(Vec::new());
                        tile_refcount.push(0);
                        new_sid
                    } else {
                        continue;
                    };

                    if seen_sids.insert(sid) {
                        sids_for_feature.push(sid);
                        source_consumers[sid].push(prep_idx);
                        tile_refcount[sid] += 1;
                    }
                }
            }

            remaining_tiles_by_feature.push(sids_for_feature.len());
            feature_unique_sids.push(sids_for_feature);
        }

        let max_in_flight = self.max_tile_in_flight();
        let max_queued_writers = batch_opts
            .max_active_tasks
            .clamp(MAX_CONCURRENT_WRITERS, 32);
        let writer_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WRITERS));
        let wave_telemetry = Arc::new(JobTelemetry::default());

        let mut fetched_tiles: HashMap<usize, Result<Option<Arc<RgbTile>>>> = HashMap::new();
        let mut fetch_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> = JoinSet::new();
        let mut writer_set: JoinSet<(usize, Result<MbtilesWriteReport>)> = JoinSet::new();
        let mut next_source_idx = 0usize;
        let mut completed_tasks = 0usize;
        let mut failed_tasks = 0usize;
        let total_runnable = prepared_tasks.len();

        let dispatch_ready_mbtiles = |prep_idx: usize,
                                      tile_refcount: &mut [usize],
                                      fetched_tiles: &mut HashMap<
            usize,
            Result<Option<Arc<RgbTile>>>,
        >,
                                      writer_set: &mut JoinSet<(
            usize,
            Result<MbtilesWriteReport>,
        )>| {
            let prep = &prepared_tasks[prep_idx];
            let task_idx = prep.task_idx;

            let mut fetch_err: Option<GehiError> = None;
            for &sid in &feature_unique_sids[prep_idx] {
                if let Some(Err(err)) = fetched_tiles.get(&sid) {
                    fetch_err = Some(err.clone());
                    break;
                }
            }

            let xyz_payload: Vec<MbtilesStreamingXyzPayload> = if fetch_err.is_none() {
                prep.xyz_entries
                    .iter()
                    .map(|e| {
                        let mut pairs = Vec::with_capacity(e.plans.len());
                        for (p, key_opt) in e.plans.iter().zip(&e.plan_source_keys) {
                            let Some(key) = key_opt else {
                                continue;
                            };
                            if let Some(&sid) = source_index.get(key)
                                && let Some(Ok(Some(rgb))) = fetched_tiles.get(&sid)
                            {
                                pairs.push((p.target_tile.clone(), Arc::clone(rgb)));
                            }
                        }
                        (e.tile, pairs)
                    })
                    .collect()
            } else {
                Vec::new()
            };

            // Decrement refcounts and evict decoded tiles immediately when refcount hits 0.
            for &sid in &feature_unique_sids[prep_idx] {
                tile_refcount[sid] = tile_refcount[sid].saturating_sub(1);
                if tile_refcount[sid] == 0 {
                    fetched_tiles.remove(&sid);
                }
            }

            if let Some(err) = fetch_err {
                writer_set.spawn(async move { (task_idx, Err(err)) });
                return;
            }

            let task = &tasks[task_idx];
            let out_path = task.out_path.clone();
            let name = task.id.clone();
            let overwrite = task.options.overwrite;
            let zoom = prep.zoom;
            let sem = Arc::clone(&writer_sem);
            writer_set.spawn(async move {
                let _permit = sem.acquire_owned().await.expect("writer semaphore closed");
                let res = tokio::task::spawn_blocking(move || {
                    finalize_streaming_task_mbtiles(&out_path, &name, zoom, overwrite, &xyz_payload)
                })
                .await
                .unwrap_or_else(|e| {
                    Err(GehiError::io(format!(
                        "Batch MBTiles finalize task panicked: {e}"
                    )))
                });
                (task_idx, res)
            });
        };

        for (prep_idx, &remaining) in remaining_tiles_by_feature.iter().enumerate() {
            if remaining == 0 {
                dispatch_ready_mbtiles(
                    prep_idx,
                    &mut tile_refcount,
                    &mut fetched_tiles,
                    &mut writer_set,
                );
            }
        }

        let spawn_fetch = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                           sid: usize| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = Arc::clone(&wave_telemetry);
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

        while !fetch_set.is_empty()
            || !writer_set.is_empty()
            || next_source_idx < global_sources.len()
        {
            if is_cancelled(cancel.as_ref()) {
                fetch_set.abort_all();
                writer_set.abort_all();
                if let Some(ref led) = ledger {
                    let _ = led.write_failure_reports();
                }
                self.egress.enqueue_bbr_state(&self.cache);
                self.cache.flush().await?;
                return Err(GehiError::cancelled("Batch download cancelled"));
            }

            while next_source_idx < global_sources.len()
                && fetch_set.len() < max_in_flight
                && writer_set.len() < max_queued_writers
            {
                spawn_fetch(&mut fetch_set, next_source_idx);
                next_source_idx += 1;
            }

            tokio::select! {
                Some(joined) = fetch_set.join_next(), if !fetch_set.is_empty() => {
                    let (sid, outcome) = joined.map_err(|e| {
                        GehiError::network(format!("MBTiles streaming fetch task join failure: {e}"))
                    })?;
                    if let Err(ref err) = outcome
                        && err.code == ErrorCode::Cancelled
                    {
                        fetch_set.abort_all();
                        writer_set.abort_all();
                        if let Some(ref led) = ledger {
                            let _ = led.write_failure_reports();
                        }
                        self.egress.enqueue_bbr_state(&self.cache);
                        self.cache.flush().await?;
                        return Err(err.clone());
                    }

                    let decoded_tile: Result<Option<Arc<RgbTile>>> =
                        outcome.map(|opt| opt.and_then(|(_rec, _jpeg, rgb, _cached)| rgb));
                    if tile_refcount[sid] > 0 {
                        fetched_tiles.insert(sid, decoded_tile);
                    }

                    for &prep_idx in &source_consumers[sid] {
                        remaining_tiles_by_feature[prep_idx] =
                            remaining_tiles_by_feature[prep_idx].saturating_sub(1);
                        if remaining_tiles_by_feature[prep_idx] == 0 {
                            dispatch_ready_mbtiles(
                                prep_idx,
                                &mut tile_refcount,
                                &mut fetched_tiles,
                                &mut writer_set,
                            );
                        }
                    }
                }
                Some(joined) = writer_set.join_next(), if !writer_set.is_empty() => {
                    let (task_idx, outcome) = joined.map_err(|e| {
                        GehiError::io(format!("Batch MBTiles finalize task panicked: {e}"))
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
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchMbtilesTaskResult {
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
                            results[task_idx] = Some(BatchMbtilesTaskResult {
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
                        wave_telemetry.cached_tiles(),
                        wave_telemetry.bytes_downloaded(),
                        format!(
                            "Packed {}/{} MBTiles tasks ({} failed)",
                            completed_tasks + failed_tasks,
                            total_runnable,
                            failed_tasks
                        ),
                    );
                }
            }
        }

        if let Some(ref led) = ledger {
            led.write_failure_reports()?;
        }

        self.egress.enqueue_bbr_state(&self.cache);
        self.cache.flush().await?;

        Ok(results
            .into_iter()
            .map(|r| r.expect("every mbtiles task populated"))
            .collect())
    }
}

fn finalize_streaming_group_gpkg(
    out_path: &Path,
    overwrite: bool,
    layers_data: &[GpkgStreamingLayerPayload],
) -> Result<GpkgWriteReport> {
    let mut writer = GpkgRasterWriter::create(out_path, overwrite)?;
    for (layer_name, zoom, items) in layers_data {
        let mut refs: Vec<(u32, u32, &[u8])> = Vec::with_capacity(items.len());
        for (col, kh_row, jpeg) in items {
            let gpkg_row = keyhole_row_to_gpkg_row(*zoom, *kh_row)?;
            refs.push((*col, gpkg_row, jpeg.as_slice()));
        }
        if refs.is_empty() {
            return Err(GehiError::no_data(format!(
                "No Google Earth tiles available for GPKG layer '{layer_name}' at zoom {zoom}"
            )));
        }
        writer.add_layer(layer_name, GpkgTileCrs::Epsg4326Keyhole, *zoom, &refs)?;
    }
    writer.finish()
}

fn finalize_streaming_task_mbtiles(
    out_path: &Path,
    name: &str,
    zoom: u8,
    overwrite: bool,
    xyz_data: &[MbtilesStreamingXyzPayload],
) -> Result<MbtilesWriteReport> {
    let mut rendered: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(xyz_data.len());
    for (tile, pairs) in xyz_data {
        let decoded_pairs: Vec<(KeyholeTile, &RgbTile)> = pairs
            .iter()
            .map(|(kh_tile, rgb)| (kh_tile.clone(), rgb.as_ref()))
            .collect();
        let rgba = render_xyz_rgba(tile.z, tile.x, tile.y, &decoded_pairs)?;
        let png_bytes = encode_rgba_png(&rgba, TILE_SIZE as u32, TILE_SIZE as u32)?;
        rendered.push((tile.x, tile.y, png_bytes));
    }

    let mut writer = MbtilesWriter::create(
        out_path,
        MbtilesOptions {
            name: name.to_owned(),
            format: Some("png".to_owned()),
            description: Some("Google Earth Historical Imagery via GEHi".to_owned()),
            overwrite,
        },
    )?;
    let refs: Vec<(u32, u32, &[u8])> = rendered
        .iter()
        .map(|(x, y, b)| (*x, *y, b.as_slice()))
        .collect();
    writer.add_tiles(zoom, &refs)?;
    writer.finish()
}
