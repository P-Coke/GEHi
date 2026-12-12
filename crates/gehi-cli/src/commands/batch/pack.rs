use crate::commands::CommandExecution;
use crate::commands::args::{BatchArgs, CliSource, GlobalArgs};
use crate::commands::helpers::{
    apply_cog_or_overviews, build_engine_config, build_wayback_client, check_overwrite_safety,
    fail_early, pack_wayback_gpkg, pack_wayback_mbtiles, sanitize_filename_component,
    sanitize_gpkg_table_name, select_wayback_release,
};
use crate::output::{
    CliBatchTaskResult, CommandOutput, ErrorEnvelope, MultiDownloadOutput, build_progress_callback,
    resolve_progress_mode,
};
use gehi_core::provider::WAYBACK_MAX_ZOOM;
use gehi_core::{
    BatchDownloadTask, BatchGpkgGroup, BatchGpkgLayerSpec, BatchOptions, GehiEngine, GehiError,
    JobLedger, JobLedgerEntry, ResolveOptions, Result, TaskLedgerStatus,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Groups multi-date tasks for the same `feature_id` into ONE multi-temporal `<feature_id>.gpkg`
/// using the Global Flattened Batch Scheduler (joint BFS + concurrent raw-JPEG fetch + JobLedger).
#[allow(clippy::too_many_arguments)]
pub(super) async fn exec_batch_gpkg(
    global: &GlobalArgs,
    args: &BatchArgs,
    tasks: Vec<BatchDownloadTask>,
    out_dir_opt: Option<PathBuf>,
    job_dir: Option<PathBuf>,
    existing_ledger: Option<&JobLedger>,
    existing_engine: Option<GehiEngine>,
    cancel: Arc<AtomicBool>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let mut grouped: BTreeMap<String, Vec<BatchDownloadTask>> = BTreeMap::new();
    for task in tasks {
        let feat_id = task
            .id
            .split('@')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&task.id)
            .to_owned();
        grouped.entry(feat_id).or_default().push(task);
    }

    let base_out_dir = out_dir_opt.clone().unwrap_or_else(|| {
        grouped
            .values()
            .next()
            .and_then(|v| v.first())
            .and_then(|t| t.out_path.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    });

    // Upfront overwrite check on every non-resumed target <feature_id>.gpkg BEFORE network.
    for feat_id in grouped.keys() {
        let gpkg_path = base_out_dir.join(format!("{}.gpkg", sanitize_filename_component(feat_id)));
        let already_done = existing_ledger.is_some_and(|led| {
            led.get(feat_id).is_some_and(|e| {
                e.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&gpkg_path).is_ok_and(|m| m.len() > 0)
            })
        });
        if already_done {
            continue;
        }
        if let Err(e) = check_overwrite_safety(&gpkg_path, args.overwrite) {
            return fail_early(e, warnings);
        }
    }

    let (failed_jsonl, failed_csv) = match job_dir.as_ref() {
        Some(dir) => (
            Some(dir.join("failed_tasks.jsonl")),
            Some(dir.join("failed_tasks.csv")),
        ),
        None => (None, None),
    };

    match args.source {
        CliSource::Google => {
            let engine = match existing_engine {
                Some(e) => e,
                None => {
                    let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb)
                    {
                        Ok(c) => c,
                        Err(e) => return fail_early(e, warnings),
                    };
                    match GehiEngine::new(cfg) {
                        Ok(e) => e,
                        Err(e) => return fail_early(e, warnings),
                    }
                }
            };

            let groups: Vec<BatchGpkgGroup> = grouped
                .into_iter()
                .map(|(feat_id, group)| {
                    let gpkg_path = base_out_dir
                        .join(format!("{}.gpkg", sanitize_filename_component(&feat_id)));
                    let layers = group
                        .into_iter()
                        .map(|t| {
                            let label = t
                                .options
                                .target_date
                                .map(|d| d.to_iso())
                                .unwrap_or_else(|| "latest".to_owned());
                            let layer_name =
                                sanitize_gpkg_table_name(&format!("ge_{label}_z{}", t.zoom));
                            BatchGpkgLayerSpec {
                                layer_name,
                                aoi: t.aoi,
                                zoom: t.zoom,
                                resolve_opts: ResolveOptions {
                                    target_date: t.options.target_date,
                                    match_policy: t.options.match_policy,
                                    max_date_diff_days: t.options.max_date_diff_days,
                                    fallback_levels: t.options.fallback_levels,
                                    max_tiles: t.options.max_tiles,
                                },
                                force_no_limit: t.options.force_no_limit,
                            }
                        })
                        .collect();
                    BatchGpkgGroup {
                        id: feat_id,
                        out_path: gpkg_path,
                        overwrite: args.overwrite,
                        layers,
                    }
                })
                .collect();

            let batch_opts = BatchOptions {
                max_active_tasks: args.max_active_tasks.clamp(1, 32),
                max_ram_bytes: args.max_ram_mb.max(16).saturating_mul(1024 * 1024),
                job_dir: job_dir.clone(),
                retry_only_retryable: args.retry_only_retryable,
            };
            let progress = build_progress_callback(resolve_progress_mode(global.progress));
            let res = engine
                .download_batch_gpkg(groups, &batch_opts, Some(cancel), progress)
                .await;
            let metrics = Some(engine.metrics());

            match res {
                Ok(raw_results) => {
                    let mut succeeded = 0usize;
                    let mut failed = 0usize;
                    let mut results = Vec::with_capacity(raw_results.len());
                    for item in raw_results {
                        let ok = item.error.is_none();
                        if ok {
                            succeeded += 1;
                        } else {
                            failed += 1;
                        }
                        results.push(CliBatchTaskResult {
                            id: item.id,
                            ok,
                            out_path: item.out_path,
                            report: None,
                            wayback_report: None,
                            gpkg_report: item.report,
                            mbtiles_report: None,
                            cog: None,
                            error: item.error.as_ref().map(ErrorEnvelope::from),
                        });
                    }
                    if failed > 0 {
                        warnings.push(format!(
                            "{}/{} batch GPKG groups failed; inspect data.results for per-group errors.",
                            failed,
                            results.len()
                        ));
                    }
                    CommandExecution {
                        result: Ok(CommandOutput::Batch(MultiDownloadOutput {
                            out_dir: Some(base_out_dir),
                            job_dir,
                            failed_tasks_jsonl: failed_jsonl,
                            failed_tasks_csv: failed_csv,
                            stac_collection_path: None,
                            total: results.len(),
                            succeeded,
                            failed,
                            results,
                        })),
                        warnings: std::mem::take(warnings),
                        metrics,
                    }
                }
                Err(e) => CommandExecution {
                    result: Err(e),
                    warnings: std::mem::take(warnings),
                    metrics,
                },
            }
        }
        CliSource::Wayback => {
            let mut ledger = match job_dir.as_ref() {
                Some(dir) => match JobLedger::open(dir) {
                    Ok(l) => Some(l),
                    Err(e) => return fail_early(e, warnings),
                },
                None => None,
            };

            let mut results = Vec::with_capacity(grouped.len());
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut runnable: Vec<(String, PathBuf, Vec<BatchDownloadTask>)> = Vec::new();

            for (feat_id, group) in grouped {
                let gpkg_path =
                    base_out_dir.join(format!("{}.gpkg", sanitize_filename_component(&feat_id)));
                if let Some(ref led) = ledger
                    && let Some(prev) = led.get(&feat_id)
                {
                    if prev.status == TaskLedgerStatus::Done
                        && std::fs::metadata(&gpkg_path).is_ok_and(|m| m.len() > 0)
                    {
                        succeeded += 1;
                        results.push(CliBatchTaskResult {
                            id: feat_id,
                            ok: true,
                            out_path: gpkg_path,
                            report: None,
                            wayback_report: None,
                            gpkg_report: None,
                            mbtiles_report: None,
                            cog: None,
                            error: None,
                        });
                        continue;
                    }
                    if args.retry_only_retryable
                        && prev.status == TaskLedgerStatus::Failed
                        && !prev.retryable
                    {
                        failed += 1;
                        let err = GehiError::invalid_input(
                            prev.error_message
                                .clone()
                                .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                        );
                        results.push(CliBatchTaskResult {
                            id: feat_id,
                            ok: false,
                            out_path: gpkg_path,
                            report: None,
                            wayback_report: None,
                            gpkg_report: None,
                            mbtiles_report: None,
                            cog: None,
                            error: Some(ErrorEnvelope::from(&err)),
                        });
                        continue;
                    }
                }
                runnable.push((feat_id, gpkg_path, group));
            }

            if !runnable.is_empty() {
                let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                let client = match build_wayback_client(&cfg) {
                    Ok(c) => Arc::new(c),
                    Err(e) => return fail_early(e, warnings),
                };
                let releases = match client.fetch_releases(false).await {
                    Ok(r) => Arc::new(r),
                    Err(e) => return fail_early(e, warnings),
                };

                let max_conc = args.max_active_tasks.clamp(1, 32);
                let mut js: tokio::task::JoinSet<(
                    String,
                    PathBuf,
                    Result<gehi_core::export::GpkgWriteReport>,
                )> = tokio::task::JoinSet::new();
                let mut iter = runnable.into_iter();
                let overwrite = args.overwrite;

                let spawn_one = |js: &mut tokio::task::JoinSet<_>,
                                 feat_id: String,
                                 gpkg_path: PathBuf,
                                 group: Vec<BatchDownloadTask>| {
                    let client = Arc::clone(&client);
                    let releases = Arc::clone(&releases);
                    js.spawn(async move {
                        let first = &group[0];
                        let mut matched = Vec::with_capacity(group.len());
                        for t in &group {
                            match select_wayback_release(
                                &releases,
                                t.options.target_date,
                                t.options.match_policy,
                                t.options.max_date_diff_days,
                            ) {
                                Ok(r) => matched.push(r),
                                Err(e) => return (feat_id, gpkg_path, Err(e)),
                            }
                        }
                        let res = pack_wayback_gpkg(
                            &client,
                            &first.aoi,
                            first.zoom.min(WAYBACK_MAX_ZOOM),
                            &matched,
                            &gpkg_path,
                            overwrite,
                        )
                        .await;
                        (feat_id, gpkg_path, res)
                    });
                };

                for _ in 0..max_conc {
                    if let Some((fid, gp, grp)) = iter.next() {
                        spawn_one(&mut js, fid, gp, grp);
                    }
                }

                while let Some(joined) = js.join_next().await {
                    if let Some((fid, gp, grp)) = iter.next() {
                        spawn_one(&mut js, fid, gp, grp);
                    }
                    let Ok((feat_id, gpkg_path, outcome)) = joined else {
                        continue;
                    };
                    match outcome {
                        Ok(rep) => {
                            succeeded += 1;
                            if let Some(ref mut led) = ledger {
                                let _ = led.record(JobLedgerEntry {
                                    task_id: feat_id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: gpkg_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: None,
                                    updated_at_utc: String::new(),
                                });
                            }
                            results.push(CliBatchTaskResult {
                                id: feat_id,
                                ok: true,
                                out_path: gpkg_path,
                                report: None,
                                wayback_report: None,
                                gpkg_report: Some(rep),
                                mbtiles_report: None,
                                cog: None,
                                error: None,
                            });
                        }
                        Err(e) => {
                            failed += 1;
                            if let Some(ref mut led) = ledger {
                                let _ = led.record(JobLedgerEntry {
                                    task_id: feat_id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: gpkg_path.clone(),
                                    error_code: Some(e.code),
                                    error_message: Some(e.message.clone()),
                                    retryable: e.retryable,
                                    provenance: None,
                                    updated_at_utc: String::new(),
                                });
                            }
                            results.push(CliBatchTaskResult {
                                id: feat_id,
                                ok: false,
                                out_path: gpkg_path,
                                report: None,
                                wayback_report: None,
                                gpkg_report: None,
                                mbtiles_report: None,
                                cog: None,
                                error: Some(ErrorEnvelope::from(&e)),
                            });
                        }
                    }
                }
            }

            if let Some(ref led) = ledger {
                let _ = led.write_failure_reports();
            }

            CommandExecution {
                result: Ok(CommandOutput::Batch(MultiDownloadOutput {
                    out_dir: Some(base_out_dir),
                    job_dir,
                    failed_tasks_jsonl: failed_jsonl,
                    failed_tasks_csv: failed_csv,
                    stac_collection_path: None,
                    total: results.len(),
                    succeeded,
                    failed,
                    results,
                })),
                warnings: std::mem::take(warnings),
                metrics: None,
            }
        }
        CliSource::All => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn exec_batch_mbtiles(
    global: &GlobalArgs,
    args: &BatchArgs,
    mut tasks: Vec<BatchDownloadTask>,
    out_dir_opt: Option<PathBuf>,
    job_dir: Option<PathBuf>,
    existing_ledger: Option<&JobLedger>,
    existing_engine: Option<GehiEngine>,
    cancel: Arc<AtomicBool>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    for task in &mut tasks {
        task.out_path = task.out_path.with_extension("mbtiles");
        task.options.overwrite = task.options.overwrite || args.overwrite;
        let already_done = existing_ledger.is_some_and(|led| {
            led.get(&task.id).is_some_and(|e| {
                e.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
            })
        });
        if already_done {
            continue;
        }
        if let Err(e) = check_overwrite_safety(&task.out_path, task.options.overwrite) {
            return fail_early(e, warnings);
        }
    }

    let (failed_jsonl, failed_csv) = match job_dir.as_ref() {
        Some(dir) => (
            Some(dir.join("failed_tasks.jsonl")),
            Some(dir.join("failed_tasks.csv")),
        ),
        None => (None, None),
    };

    match args.source {
        CliSource::Google => {
            let engine = match existing_engine {
                Some(e) => e,
                None => {
                    let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb)
                    {
                        Ok(c) => c,
                        Err(e) => return fail_early(e, warnings),
                    };
                    match GehiEngine::new(cfg) {
                        Ok(e) => e,
                        Err(e) => return fail_early(e, warnings),
                    }
                }
            };
            let batch_opts = BatchOptions {
                max_active_tasks: args.max_active_tasks.clamp(1, 32),
                max_ram_bytes: args.max_ram_mb.max(16).saturating_mul(1024 * 1024),
                job_dir: job_dir.clone(),
                retry_only_retryable: args.retry_only_retryable,
            };
            let progress = build_progress_callback(resolve_progress_mode(global.progress));
            let res = engine
                .download_batch_mbtiles(tasks, &batch_opts, Some(cancel), progress)
                .await;
            let metrics = Some(engine.metrics());

            match res {
                Ok(raw_results) => {
                    let mut succeeded = 0usize;
                    let mut failed = 0usize;
                    let mut results = Vec::with_capacity(raw_results.len());
                    for item in raw_results {
                        let ok = item.error.is_none();
                        if ok {
                            succeeded += 1;
                        } else {
                            failed += 1;
                        }
                        results.push(CliBatchTaskResult {
                            id: item.id,
                            ok,
                            out_path: item.out_path,
                            report: None,
                            wayback_report: None,
                            gpkg_report: None,
                            mbtiles_report: item.report,
                            cog: None,
                            error: item.error.as_ref().map(ErrorEnvelope::from),
                        });
                    }
                    CommandExecution {
                        result: Ok(CommandOutput::Batch(MultiDownloadOutput {
                            out_dir: out_dir_opt,
                            job_dir,
                            failed_tasks_jsonl: failed_jsonl,
                            failed_tasks_csv: failed_csv,
                            stac_collection_path: None,
                            total: results.len(),
                            succeeded,
                            failed,
                            results,
                        })),
                        warnings: std::mem::take(warnings),
                        metrics,
                    }
                }
                Err(e) => CommandExecution {
                    result: Err(e),
                    warnings: std::mem::take(warnings),
                    metrics,
                },
            }
        }
        CliSource::Wayback => {
            let mut ledger = match job_dir.as_ref() {
                Some(dir) => match JobLedger::open(dir) {
                    Ok(l) => Some(l),
                    Err(e) => return fail_early(e, warnings),
                },
                None => None,
            };

            let mut results = Vec::with_capacity(tasks.len());
            let mut succeeded = 0usize;
            let mut failed = 0usize;
            let mut runnable = Vec::new();

            for task in tasks {
                if let Some(ref led) = ledger
                    && let Some(prev) = led.get(&task.id)
                {
                    if prev.status == TaskLedgerStatus::Done
                        && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
                    {
                        succeeded += 1;
                        results.push(CliBatchTaskResult {
                            id: task.id,
                            ok: true,
                            out_path: task.out_path,
                            report: None,
                            wayback_report: None,
                            gpkg_report: None,
                            mbtiles_report: None,
                            cog: None,
                            error: None,
                        });
                        continue;
                    }
                    if args.retry_only_retryable
                        && prev.status == TaskLedgerStatus::Failed
                        && !prev.retryable
                    {
                        failed += 1;
                        let err = GehiError::invalid_input(
                            prev.error_message
                                .clone()
                                .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                        );
                        results.push(CliBatchTaskResult {
                            id: task.id,
                            ok: false,
                            out_path: task.out_path,
                            report: None,
                            wayback_report: None,
                            gpkg_report: None,
                            mbtiles_report: None,
                            cog: None,
                            error: Some(ErrorEnvelope::from(&err)),
                        });
                        continue;
                    }
                }
                runnable.push(task);
            }

            if !runnable.is_empty() {
                let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                let client = match build_wayback_client(&cfg) {
                    Ok(c) => Arc::new(c),
                    Err(e) => return fail_early(e, warnings),
                };
                let releases = match client.fetch_releases(false).await {
                    Ok(r) => Arc::new(r),
                    Err(e) => return fail_early(e, warnings),
                };

                let max_conc = args.max_active_tasks.clamp(1, 32);
                let mut js: tokio::task::JoinSet<(
                    String,
                    PathBuf,
                    Result<gehi_core::export::MbtilesWriteReport>,
                )> = tokio::task::JoinSet::new();
                let mut iter = runnable.into_iter();

                let spawn_one = |js: &mut tokio::task::JoinSet<_>, task: BatchDownloadTask| {
                    let client = Arc::clone(&client);
                    let releases = Arc::clone(&releases);
                    js.spawn(async move {
                        let rel = match select_wayback_release(
                            &releases,
                            task.options.target_date,
                            task.options.match_policy,
                            task.options.max_date_diff_days,
                        ) {
                            Ok(r) => r,
                            Err(e) => return (task.id, task.out_path, Err(e)),
                        };
                        let res = pack_wayback_mbtiles(
                            &client,
                            &task.aoi,
                            task.zoom.min(WAYBACK_MAX_ZOOM),
                            rel,
                            &task.id,
                            &task.out_path,
                            task.options.overwrite,
                        )
                        .await;
                        (task.id, task.out_path, res)
                    });
                };

                for _ in 0..max_conc {
                    if let Some(t) = iter.next() {
                        spawn_one(&mut js, t);
                    }
                }

                while let Some(joined) = js.join_next().await {
                    if let Some(t) = iter.next() {
                        spawn_one(&mut js, t);
                    }
                    let Ok((task_id, out_path, outcome)) = joined else {
                        continue;
                    };
                    match outcome {
                        Ok(rep) => {
                            succeeded += 1;
                            if let Some(ref mut led) = ledger {
                                let _ = led.record(JobLedgerEntry {
                                    task_id: task_id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: out_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: None,
                                    updated_at_utc: String::new(),
                                });
                            }
                            results.push(CliBatchTaskResult {
                                id: task_id,
                                ok: true,
                                out_path,
                                report: None,
                                wayback_report: None,
                                gpkg_report: None,
                                mbtiles_report: Some(rep),
                                cog: None,
                                error: None,
                            });
                        }
                        Err(e) => {
                            failed += 1;
                            if let Some(ref mut led) = ledger {
                                let _ = led.record(JobLedgerEntry {
                                    task_id: task_id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: out_path.clone(),
                                    error_code: Some(e.code),
                                    error_message: Some(e.message.clone()),
                                    retryable: e.retryable,
                                    provenance: None,
                                    updated_at_utc: String::new(),
                                });
                            }
                            results.push(CliBatchTaskResult {
                                id: task_id,
                                ok: false,
                                out_path,
                                report: None,
                                wayback_report: None,
                                gpkg_report: None,
                                mbtiles_report: None,
                                cog: None,
                                error: Some(ErrorEnvelope::from(&e)),
                            });
                        }
                    }
                }
            }

            if let Some(ref led) = ledger {
                let _ = led.write_failure_reports();
            }

            CommandExecution {
                result: Ok(CommandOutput::Batch(MultiDownloadOutput {
                    out_dir: out_dir_opt,
                    job_dir,
                    failed_tasks_jsonl: failed_jsonl,
                    failed_tasks_csv: failed_csv,
                    stac_collection_path: None,
                    total: results.len(),
                    succeeded,
                    failed,
                    results,
                })),
                warnings: std::mem::take(warnings),
                metrics: None,
            }
        }
        CliSource::All => unreachable!(),
    }
}

/// Executes a slice of Esri Wayback GeoTIFF batch tasks with cross-task tile deduplication,
/// bounded concurrency, and optional persistent `JobLedger` resume support.
pub(super) async fn run_wayback_tif_tasks(
    global: &GlobalArgs,
    args: &BatchArgs,
    tasks: Vec<BatchDownloadTask>,
    job_dir: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Result<Vec<CliBatchTaskResult>> {
    let mut ledger = match job_dir {
        Some(dir) => Some(JobLedger::open(dir)?),
        None => None,
    };

    let cfg = build_engine_config(global, warnings, None, args.max_raster_mb)?;
    let mut results: Vec<Option<CliBatchTaskResult>> = vec![None; tasks.len()];
    let mut pending_tasks: Vec<(usize, BatchDownloadTask)> = Vec::new();

    for (idx, task) in tasks.into_iter().enumerate() {
        if let Some(ref led) = ledger
            && let Some(prev) = led.get(&task.id)
        {
            if prev.status == TaskLedgerStatus::Done
                && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
            {
                results[idx] = Some(CliBatchTaskResult {
                    id: task.id,
                    ok: true,
                    out_path: task.out_path,
                    report: None,
                    wayback_report: None,
                    gpkg_report: None,
                    mbtiles_report: None,
                    cog: None,
                    error: None,
                });
                continue;
            }
            if args.retry_only_retryable
                && prev.status == TaskLedgerStatus::Failed
                && !prev.retryable
            {
                let err = GehiError::invalid_input(
                    prev.error_message
                        .clone()
                        .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                );
                results[idx] = Some(CliBatchTaskResult {
                    id: task.id,
                    ok: false,
                    out_path: task.out_path,
                    report: None,
                    wayback_report: None,
                    gpkg_report: None,
                    mbtiles_report: None,
                    cog: None,
                    error: Some(ErrorEnvelope::from(&err)),
                });
                continue;
            }
        }
        pending_tasks.push((idx, task));
    }

    // All tasks satisfied by ledger -> skip Wayback client & network completely!
    if pending_tasks.is_empty() {
        return Ok(results.into_iter().flatten().collect());
    }

    let client = Arc::new(build_wayback_client(&cfg)?);
    let releases = Arc::new(client.fetch_releases(false).await?);

    let mut runnable: Vec<(
        usize,
        BatchDownloadTask,
        gehi_core::provider::WaybackRelease,
    )> = Vec::new();
    let mut prefetch_reqs: Vec<(
        gehi_core::provider::WaybackRelease,
        gehi_core::provider::WaybackTile,
    )> = Vec::new();

    for (idx, task) in pending_tasks {
        match select_wayback_release(
            &releases,
            task.options.target_date,
            task.options.match_policy,
            task.options.max_date_diff_days,
        ) {
            Ok(rel) => {
                let z = task.zoom.min(WAYBACK_MAX_ZOOM);
                if let Ok(tiles) = gehi_core::provider::aoi_to_xyz_tiles(&task.aoi, z) {
                    for tile in tiles {
                        prefetch_reqs.push((rel.clone(), tile));
                    }
                }
                runnable.push((idx, task, rel.clone()));
            }
            Err(e) => {
                if let Some(ref mut led) = ledger {
                    let _ = led.record(JobLedgerEntry {
                        task_id: task.id.clone(),
                        status: TaskLedgerStatus::Failed,
                        out_path: task.out_path.clone(),
                        error_code: Some(e.code),
                        error_message: Some(e.message.clone()),
                        retryable: e.retryable,
                        provenance: None,
                        updated_at_utc: String::new(),
                    });
                }
                results[idx] = Some(CliBatchTaskResult {
                    id: task.id,
                    ok: false,
                    out_path: task.out_path,
                    report: None,
                    wayback_report: None,
                    gpkg_report: None,
                    mbtiles_report: None,
                    cog: None,
                    error: Some(ErrorEnvelope::from(&e)),
                });
            }
        }
    }

    if !runnable.is_empty() {
        let prefetched = Arc::new(client.fetch_unique_tiles_map(&prefetch_reqs, true).await?);

        type WaybackTifOutcome = Result<(
            gehi_core::provider::WaybackDownloadReport,
            Option<gehi_core::export::CogReport>,
        )>;
        let max_conc = args.max_active_tasks.clamp(1, 32);
        let mut js: tokio::task::JoinSet<(usize, String, PathBuf, WaybackTifOutcome)> =
            tokio::task::JoinSet::new();
        let mut iter = runnable.into_iter();
        let gdalwarp_bin = cfg.gdalwarp_bin.clone();
        let default_max_raster = cfg.max_raster_bytes;
        let want_cog = args.cog;
        let want_ov = args.overviews;

        let spawn_one = |js: &mut tokio::task::JoinSet<_>,
                         idx: usize,
                         task: BatchDownloadTask,
                         rel: gehi_core::provider::WaybackRelease| {
            let client = Arc::clone(&client);
            let prefetched = Arc::clone(&prefetched);
            let gdalwarp_bin = gdalwarp_bin.clone();
            js.spawn(async move {
                let wb_opts = gehi_core::provider::WaybackDownloadOptions {
                    compression: task.options.compression,
                    jpeg_passthrough: task.options.jpeg_passthrough && !want_cog && !want_ov,
                    alpha: task.options.alpha,
                    clip_aoi: task.options.clip_to_aoi,
                    bigtiff: task.options.bigtiff,
                    world_file: task.options.world_file,
                    preview_png: task.options.preview_png.clone(),
                    preview_max_edge: task.options.preview_max_edge,
                    write_provenance: task.options.write_provenance,
                    provenance_path: task.options.provenance_path.clone(),
                    target_crs: task.options.target_crs.clone(),
                    gdalwarp_bin,
                    max_raster_bytes: task.options.max_raster_bytes.unwrap_or(default_max_raster),
                    overwrite: task.options.overwrite,
                };
                let res = match client
                    .download_geotiff_with_prefetched(
                        &task.aoi,
                        task.zoom.min(WAYBACK_MAX_ZOOM),
                        &rel,
                        &task.out_path,
                        &wb_opts,
                        Some(&prefetched),
                    )
                    .await
                {
                    Ok(wrep) => {
                        let cog = apply_cog_or_overviews(
                            &wrep.path,
                            task.options.compression,
                            task.options.bigtiff,
                            want_cog,
                            want_ov,
                        )
                        .await
                        .ok()
                        .flatten();
                        Ok((wrep, cog))
                    }
                    Err(e) => Err(e),
                };
                (idx, task.id, task.out_path, res)
            });
        };

        for _ in 0..max_conc {
            if let Some((idx, task, rel)) = iter.next() {
                spawn_one(&mut js, idx, task, rel);
            }
        }

        while let Some(joined) = js.join_next().await {
            if let Some((idx, task, rel)) = iter.next() {
                spawn_one(&mut js, idx, task, rel);
            }
            let Ok((idx, task_id, out_path, outcome)) = joined else {
                continue;
            };
            match outcome {
                Ok((wrep, cog)) => {
                    if let Some(ref mut led) = ledger {
                        let _ = led.record(JobLedgerEntry {
                            task_id: task_id.clone(),
                            status: TaskLedgerStatus::Done,
                            out_path: out_path.clone(),
                            error_code: None,
                            error_message: None,
                            retryable: false,
                            provenance: None,
                            updated_at_utc: String::new(),
                        });
                    }
                    results[idx] = Some(CliBatchTaskResult {
                        id: task_id,
                        ok: true,
                        out_path,
                        report: None,
                        wayback_report: Some(wrep),
                        gpkg_report: None,
                        mbtiles_report: None,
                        cog,
                        error: None,
                    });
                }
                Err(e) => {
                    if let Some(ref mut led) = ledger {
                        let _ = led.record(JobLedgerEntry {
                            task_id: task_id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: out_path.clone(),
                            error_code: Some(e.code),
                            error_message: Some(e.message.clone()),
                            retryable: e.retryable,
                            provenance: None,
                            updated_at_utc: String::new(),
                        });
                    }
                    results[idx] = Some(CliBatchTaskResult {
                        id: task_id,
                        ok: false,
                        out_path,
                        report: None,
                        wayback_report: None,
                        gpkg_report: None,
                        mbtiles_report: None,
                        cog: None,
                        error: Some(ErrorEnvelope::from(&e)),
                    });
                }
            }
        }
    }

    Ok(results.into_iter().flatten().collect())
}

pub(super) async fn exec_batch_wayback_tif(
    global: &GlobalArgs,
    args: &BatchArgs,
    tasks: Vec<BatchDownloadTask>,
    out_dir_opt: Option<PathBuf>,
    job_dir: Option<PathBuf>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let results =
        match run_wayback_tif_tasks(global, args, tasks, job_dir.as_deref(), warnings).await {
            Ok(r) => r,
            Err(e) => return fail_early(e, warnings),
        };
    let succeeded = results.iter().filter(|r| r.ok).count();
    let failed = results.len().saturating_sub(succeeded);

    let (failed_jsonl, failed_csv) = match job_dir.as_ref() {
        Some(dir) => match JobLedger::open(dir).and_then(|l| l.write_failure_reports()) {
            Ok((j, c)) => (Some(j), Some(c)),
            Err(_) => (None, None),
        },
        None => (None, None),
    };

    let stac_collection_path = if let Some(ref stac_dir) = args.out_stac {
        let stac_items: Vec<gehi_core::export::StacItemInput> = results
            .iter()
            .filter_map(|item| {
                item.wayback_report.as_ref().map(|wrep| {
                    gehi_core::export::StacItemInput::from_wayback_report(
                        &item.id,
                        wrep,
                        item.cog.is_some() && args.cog,
                    )
                })
            })
            .collect();
        match gehi_core::export::write_stac_collection(
            "gehi-wayback-batch",
            "GEHi Wayback Batch Collection",
            "STAC 1.0.0 collection generated by gehi batch --source wayback",
            &stac_items,
            stac_dir,
            args.overwrite,
        ) {
            Ok(rep) => Some(rep.collection_path),
            Err(e) => {
                warnings.push(format!("STAC collection export failed: {}", e.message));
                None
            }
        }
    } else {
        None
    };

    CommandExecution {
        result: Ok(CommandOutput::Batch(MultiDownloadOutput {
            out_dir: out_dir_opt,
            job_dir,
            failed_tasks_jsonl: failed_jsonl,
            failed_tasks_csv: failed_csv,
            stac_collection_path,
            total: results.len(),
            succeeded,
            failed,
            results,
        })),
        warnings: std::mem::take(warnings),
        metrics: None,
    }
}
