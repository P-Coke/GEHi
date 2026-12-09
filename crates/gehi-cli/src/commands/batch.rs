use crate::commands::CommandExecution;
use crate::commands::args::{BatchArgs, CliPackFormat, CliSource, GlobalArgs};
use crate::commands::catalog::query_wayback_catalog;
use crate::commands::helpers::{
    apply_cog_or_overviews, build_engine_config, build_wayback_client,
    check_download_outputs_overwrite, check_overwrite_safety, fail_early, pack_wayback_gpkg,
    pack_wayback_mbtiles, parse_compression_str, parse_target_date, read_single_aoi,
    resolve_compression, sanitize_filename_component, sanitize_gpkg_table_name,
    select_wayback_release, summarize_batch_results, validate_fallback,
};
use crate::output::{
    CliBatchTaskResult, CommandOutput, ErrorEnvelope, MultiDownloadOutput, build_progress_callback,
    resolve_progress_mode,
};
use gehi_core::provider::WAYBACK_MAX_ZOOM;
use gehi_core::vector::read_features;
use gehi_core::{
    Aoi, BBox, BatchDownloadTask, BatchGpkgGroup, BatchGpkgLayerSpec, BatchOptions, BigTiffMode,
    CatalogOptions, DateMatchPolicy, DownloadOptions, FeatureSelectionRule, FeatureSpec,
    GehiEngine, GehiError, ImagerySource, JobLedger, JobLedgerEntry, MAX_LEVEL, ResampleMode,
    ResolveOptions, Result, SelectionRule, TaskLedgerStatus, compile_from_catalog_csv,
    compile_selection,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum BboxInput {
    Str(String),
    Arr([f64; 4]),
}

#[derive(Debug, Deserialize)]
struct BatchTaskSpec {
    id: Option<String>,
    bbox: Option<BboxInput>,
    aoi: Option<PathBuf>,
    wkt: Option<String>,
    zoom: u8,
    date: Option<String>,
    #[serde(rename = "match", alias = "match_policy")]
    match_policy: Option<String>,
    max_date_diff_days: Option<u32>,
    fallback_levels: Option<u8>,
    output: PathBuf,
    compression: Option<String>,
    jpeg_quality: Option<u8>,
    alpha: Option<bool>,
    clip_aoi: Option<bool>,
    crs: Option<String>,
    max_tiles: Option<usize>,
    max_raster_mb: Option<u64>,
    preview_png: Option<PathBuf>,
    preview_max_edge: Option<u32>,
    provenance: Option<bool>,
    world_file: Option<bool>,
    resample: Option<String>,
    overwrite: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RulesFileDoc {
    FeatureRules(Vec<FeatureSelectionRule>),
    GlobalRules(Vec<SelectionRule>),
    Wrapped {
        zoom: Option<u8>,
        rules: Vec<FeatureSelectionRule>,
    },
}

pub async fn exec_batch(
    global: &GlobalArgs,
    args: &BatchArgs,
    cancel: Arc<AtomicBool>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    if args.source == CliSource::All {
        return fail_early(
            GehiError::invalid_input(
                "gehi batch requires a concrete --source ('google' or 'wayback'), not 'all'",
            )
            .with_hint("Use --source google or --source wayback for batch downloads."),
            warnings,
        );
    }

    let (compression, jpeg_passthrough) =
        match resolve_compression(args.compression, args.jpeg_quality) {
            Ok(c) => c,
            Err(e) => return fail_early(e, warnings),
        };
    if let Some(mb) = args.max_raster_mb
        && mb == 0
    {
        return fail_early(
            GehiError::invalid_input("--max-raster-mb must be >= 1"),
            warnings,
        );
    }
    let max_raster_bytes = args.max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024));

    let base_opts = DownloadOptions {
        target_date: None,
        match_policy: DateMatchPolicy::OnOrBefore,
        max_date_diff_days: None,
        fallback_levels: 0,
        resample_mode: args.resample.into(),
        compression,
        jpeg_passthrough: jpeg_passthrough && !args.overviews && !args.cog,
        alpha: args.alpha,
        clip_to_aoi: args.clip_aoi,
        bigtiff: args.bigtiff.into(),
        world_file: args.world_file,
        preview_png: None,
        preview_max_edge: 1024,
        write_provenance: args.provenance,
        provenance_path: None,
        target_crs: args.crs.clone(),
        max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
        force_no_limit: args.max_tiles == 0,
        overwrite: args.overwrite,
        max_raster_bytes,
    };

    let effective_job_dir = args.resume.clone().or_else(|| args.job_dir.clone());
    let manifest_path = args.tasks.as_ref().or(args.manifest.as_ref());

    if manifest_path.is_some() && args.spec.is_some() {
        return fail_early(
            GehiError::invalid_input(
                "Specify either --tasks/--manifest OR --aoi + --spec, not both",
            ),
            warnings,
        );
    }
    if manifest_path.is_none() && args.spec.is_none() {
        return fail_early(
            GehiError::invalid_input(
                "gehi batch requires either --tasks/--manifest <FILE> or --aoi <VECTOR> --spec <RULES.JSON>",
            )
            .with_hint(
                "When using --resume <JOB_DIR>, also pass the original --tasks/--manifest or --aoi --spec.",
            ),
            warnings,
        );
    }

    // Build tasks list from either manifest (auto-detecting catalog.csv vs JSONL) or declarative --spec.
    let (tasks, out_dir_opt, existing_engine) = if let Some(mpath) = manifest_path {
        let is_csv = match detect_is_catalog_csv(mpath) {
            Ok(b) => b,
            Err(e) => return fail_early(e, warnings),
        };
        if is_csv {
            let Some(ref aoi_path) = args.aoi else {
                return fail_early(
                    GehiError::invalid_input(
                        "catalog.csv batch manifest requires --aoi <VECTOR_FILE> to resolve feature geometries",
                    ),
                    warnings,
                );
            };
            let vf = match read_features(aoi_path, args.id_field.as_deref()) {
                Ok(f) => f,
                Err(e) => return fail_early(e, warnings),
            };
            let features: Vec<FeatureSpec> = vf
                .into_iter()
                .map(|f| FeatureSpec {
                    id: f.id,
                    aoi: f.aoi,
                    properties: f.properties,
                })
                .collect();
            let out_dir = args.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));
            let compiled = match compile_from_catalog_csv(mpath, &features, &out_dir, &base_opts) {
                Ok(t) => t,
                Err(e) => return fail_early(e, warnings),
            };
            (compiled, Some(out_dir), None)
        } else {
            let parsed = match parse_jsonl_tasks(mpath, args) {
                Ok(t) => t,
                Err(e) => return fail_early(e, warnings),
            };
            (parsed, args.out_dir.clone(), None)
        }
    } else {
        // Declarative --aoi <vector> --spec <rules.json>
        let Some(ref aoi_path) = args.aoi else {
            return fail_early(
                GehiError::invalid_input("--spec requires --aoi <VECTOR_FILE>"),
                warnings,
            );
        };
        let spec_path = args.spec.as_ref().expect("checked above");
        let vf = match read_features(aoi_path, args.id_field.as_deref()) {
            Ok(f) => f,
            Err(e) => return fail_early(e, warnings),
        };
        let features: Vec<FeatureSpec> = vf
            .into_iter()
            .map(|f| FeatureSpec {
                id: f.id,
                aoi: f.aoi,
                properties: f.properties,
            })
            .collect();
        let (rules, spec_zoom) = match parse_rules_file(spec_path) {
            Ok(v) => v,
            Err(e) => return fail_early(e, warnings),
        };
        let zoom = args.zoom.or(spec_zoom).unwrap_or(16);
        let out_dir = args.out_dir.clone().unwrap_or_else(|| PathBuf::from("."));

        let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
            Ok(c) => c,
            Err(e) => return fail_early(e, warnings),
        };
        let cat_opts = CatalogOptions {
            zoom,
            source: match args.source {
                CliSource::Wayback => ImagerySource::EsriWayback,
                CliSource::Google | CliSource::All => ImagerySource::GoogleEarth,
            },
            max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
            force_no_limit: args.max_tiles == 0,
            ..CatalogOptions::default()
        };

        let (catalog, engine_opt) = match args.source {
            CliSource::Google => {
                let engine = match GehiEngine::new(cfg) {
                    Ok(e) => e,
                    Err(e) => return fail_early(e, warnings),
                };
                let cat = match engine.query_catalog(&features, &cat_opts).await {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                (cat, Some(engine))
            }
            CliSource::Wayback => {
                let client = match build_wayback_client(&cfg) {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                let cat = match query_wayback_catalog(&client, &features, &cat_opts).await {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                (cat, None)
            }
            CliSource::All => unreachable!(),
        };

        let compiled = match compile_selection(&catalog, &features, &rules, &out_dir, &base_opts) {
            Ok(t) => t,
            Err(e) => return fail_early(e, warnings),
        };
        (compiled, Some(out_dir), engine_opt)
    };

    if tasks.is_empty() {
        return fail_early(
            GehiError::invalid_input(
                "Batch produced zero download tasks (check select==1 or selection rules)",
            ),
            warnings,
        );
    }

    // Check existing ledger state so already-completed resumed tasks don't fail upfront overwrite checks!
    let existing_ledger = match effective_job_dir.as_ref() {
        Some(dir) => match JobLedger::open(dir) {
            Ok(l) => Some(l),
            Err(e) => return fail_early(e, warnings),
        },
        None => None,
    };

    // Upfront overwrite check for GeoTIFF mode (before initializing engine / touching network).
    if args.pack == CliPackFormat::Tif {
        for task in &tasks {
            let already_done = existing_ledger.as_ref().is_some_and(|led| {
                led.get(&task.id).is_some_and(|e| {
                    e.status == TaskLedgerStatus::Done
                        && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
                })
            });
            if already_done {
                continue;
            }
            if let Err(e) = check_download_outputs_overwrite(&task.out_path, &task.options) {
                return fail_early(e, warnings);
            }
        }
    }

    // Dispatch by --pack format
    match args.pack {
        CliPackFormat::Gpkg => {
            return exec_batch_gpkg(
                global,
                args,
                tasks,
                out_dir_opt,
                effective_job_dir,
                existing_ledger.as_ref(),
                existing_engine,
                cancel,
                warnings,
            )
            .await;
        }
        CliPackFormat::Mbtiles => {
            return exec_batch_mbtiles(
                global,
                args,
                tasks,
                out_dir_opt,
                effective_job_dir,
                existing_ledger.as_ref(),
                existing_engine,
                cancel,
                warnings,
            )
            .await;
        }
        CliPackFormat::Tif => {}
    }

    // --pack tif + --source wayback
    if args.source == CliSource::Wayback {
        return exec_batch_wayback_tif(
            global,
            args,
            tasks,
            out_dir_opt,
            effective_job_dir,
            warnings,
        )
        .await;
    }

    // --pack tif + --source google -> GehiEngine's Global Flattened Batch Scheduler!
    let engine = match existing_engine {
        Some(e) => e,
        None => {
            let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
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
        job_dir: effective_job_dir.clone(),
        retry_only_retryable: args.retry_only_retryable,
    };

    let progress = build_progress_callback(resolve_progress_mode(global.progress));
    let res = engine
        .download_batch_with_options(tasks, &batch_opts, Some(cancel), progress)
        .await;
    let metrics = Some(engine.metrics());

    match res {
        Ok(raw_results) => {
            let (failed_jsonl, failed_csv) = match effective_job_dir.as_ref() {
                Some(dir) => (
                    Some(dir.join("failed_tasks.jsonl")),
                    Some(dir.join("failed_tasks.csv")),
                ),
                None => (None, None),
            };
            let mut summary = summarize_batch_results(
                out_dir_opt,
                effective_job_dir,
                failed_jsonl,
                failed_csv,
                raw_results,
            );
            if args.cog || args.overviews {
                for item in &mut summary.results {
                    if item.ok && item.report.is_some() {
                        match apply_cog_or_overviews(
                            &item.out_path,
                            base_opts.compression,
                            base_opts.bigtiff,
                            args.cog,
                            args.overviews,
                        ) {
                            Ok(c) => item.cog = c,
                            Err(e) => warnings.push(format!(
                                "COG/overviews failed for '{}': {}",
                                item.out_path.display(),
                                e.message
                            )),
                        }
                    }
                }
            }
            if summary.failed > 0 {
                warnings.push(format!(
                    "{}/{} batch tasks failed; inspect data.results for per-task errors.",
                    summary.failed, summary.total
                ));
            }
            CommandExecution {
                result: Ok(CommandOutput::Batch(summary)),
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

/// Groups multi-date tasks for the same `feature_id` into ONE multi-temporal `<feature_id>.gpkg`
/// using the Global Flattened Batch Scheduler (joint BFS + concurrent raw-JPEG fetch + JobLedger).
#[allow(clippy::too_many_arguments)]
async fn exec_batch_gpkg(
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
async fn exec_batch_mbtiles(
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

async fn exec_batch_wayback_tif(
    global: &GlobalArgs,
    args: &BatchArgs,
    tasks: Vec<BatchDownloadTask>,
    out_dir_opt: Option<PathBuf>,
    job_dir: Option<PathBuf>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let mut ledger = match job_dir.as_ref() {
        Some(dir) => match JobLedger::open(dir) {
            Ok(l) => Some(l),
            Err(e) => return fail_early(e, warnings),
        },
        None => None,
    };

    let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };
    let client = match build_wayback_client(&cfg) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };
    let releases = match client.fetch_releases(false).await {
        Ok(r) => r,
        Err(e) => return fail_early(e, warnings),
    };

    let mut results = Vec::with_capacity(tasks.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;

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
                let err = GehiError::invalid_input(
                    prev.error_message
                        .clone()
                        .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                );
                failed += 1;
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

        let outcome = match select_wayback_release(
            &releases,
            task.options.target_date,
            task.options.match_policy,
            task.options.max_date_diff_days,
        ) {
            Ok(rel) => {
                client
                    .download_geotiff(
                        &task.aoi,
                        task.zoom.min(WAYBACK_MAX_ZOOM),
                        rel,
                        &task.out_path,
                        task.options.compression,
                        task.options.alpha,
                        task.options.clip_to_aoi,
                        task.options.overwrite,
                    )
                    .await
            }
            Err(e) => Err(e),
        };

        match outcome {
            Ok(wrep) => {
                let cog = apply_cog_or_overviews(
                    &wrep.path,
                    task.options.compression,
                    task.options.bigtiff,
                    args.cog,
                    args.overviews,
                )
                .ok()
                .flatten();
                if let Some(ref mut led) = ledger {
                    let _ = led.record(JobLedgerEntry {
                        task_id: task.id.clone(),
                        status: TaskLedgerStatus::Done,
                        out_path: task.out_path.clone(),
                        error_code: None,
                        error_message: None,
                        retryable: false,
                        provenance: None,
                        updated_at_utc: String::new(),
                    });
                }
                succeeded += 1;
                results.push(CliBatchTaskResult {
                    id: task.id,
                    ok: true,
                    out_path: task.out_path,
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
                failed += 1;
                results.push(CliBatchTaskResult {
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

    let (failed_jsonl, failed_csv) = match ledger.as_ref() {
        Some(led) => match led.write_failure_reports() {
            Ok((j, c)) => (Some(j), Some(c)),
            Err(_) => (None, None),
        },
        None => (None, None),
    };

    CommandExecution {
        result: Ok(CommandOutput::Batch(MultiDownloadOutput {
            out_dir: out_dir_opt,
            job_dir,
            failed_tasks_jsonl: failed_jsonl,
            failed_tasks_csv: failed_csv,
            total: results.len(),
            succeeded,
            failed,
            results,
        })),
        warnings: std::mem::take(warnings),
        metrics: None,
    }
}

fn detect_is_catalog_csv(path: &Path) -> Result<bool> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
    {
        return Ok(true);
    }
    let raw = std::fs::read_to_string(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read batch manifest '{}': {e}",
            path.display()
        ))
    })?;
    let first_non_empty = raw.lines().map(str::trim).find(|l| !l.is_empty());
    Ok(first_non_empty.is_some_and(|l| !l.starts_with('{') && l.contains("feature_id")))
}

fn parse_rules_file(path: &Path) -> Result<(Vec<FeatureSelectionRule>, Option<u8>)> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read selection rules file '{}': {e}",
            path.display()
        ))
    })?;
    let doc: RulesFileDoc = serde_json::from_str(&raw).map_err(|e| {
        GehiError::invalid_input(format!(
            "Invalid selection rules JSON in '{}': {e}",
            path.display()
        ))
    })?;
    match doc {
        RulesFileDoc::FeatureRules(rules) => Ok((rules, None)),
        RulesFileDoc::GlobalRules(rules) => Ok((
            rules
                .into_iter()
                .map(FeatureSelectionRule::global)
                .collect(),
            None,
        )),
        RulesFileDoc::Wrapped { zoom, rules } => Ok((rules, zoom)),
    }
}

fn parse_jsonl_tasks(path: &Path, args: &BatchArgs) -> Result<Vec<BatchDownloadTask>> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read batch tasks file '{}': {e}",
            path.display()
        ))
    })?;

    let mut tasks = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let spec: BatchTaskSpec = serde_json::from_str(trimmed).map_err(|e| {
            GehiError::invalid_input(format!(
                "Invalid JSON on line {line_no} of '{}': {e}",
                path.display()
            ))
        })?;

        let aoi_count = usize::from(spec.bbox.is_some())
            + usize::from(spec.aoi.is_some())
            + usize::from(spec.wkt.is_some());
        if aoi_count != 1 {
            return Err(GehiError::invalid_input(format!(
                "Batch task on line {line_no} must specify exactly one of bbox, aoi, or wkt"
            )));
        }
        let aoi = match (&spec.bbox, &spec.aoi, &spec.wkt) {
            (Some(BboxInput::Str(s)), _, _) => Aoi::from_bbox(BBox::parse_str(s)?),
            (Some(BboxInput::Arr([w, s, e, n])), _, _) => {
                Aoi::from_bbox(BBox::new(*w, *s, *e, *n)?)
            }
            (_, Some(p), _) => read_single_aoi(p, args.id_field.as_deref())?,
            (_, _, Some(wkt)) => Aoi::from_wkt_str(wkt)?,
            _ => unreachable!(),
        };

        if spec.zoom > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Batch task line {line_no}: zoom {} exceeds MAX_LEVEL ({MAX_LEVEL})",
                spec.zoom
            )));
        }

        let fallback_levels = spec.fallback_levels.unwrap_or(0);
        validate_fallback(fallback_levels)?;

        let target_date = parse_target_date(spec.date.as_deref().unwrap_or("latest"))?;
        let match_policy =
            DateMatchPolicy::parse_str(spec.match_policy.as_deref().unwrap_or("on_or_before"))?;
        let (compression, jpeg_passthrough) = match spec.compression.as_deref() {
            Some(s) => parse_compression_str(s, spec.jpeg_quality.unwrap_or(args.jpeg_quality))?,
            None => resolve_compression(
                args.compression,
                spec.jpeg_quality.unwrap_or(args.jpeg_quality),
            )?,
        };
        let resample_mode = match spec
            .resample
            .as_deref()
            .unwrap_or("nearest")
            .to_ascii_lowercase()
            .as_str()
        {
            "nearest" => ResampleMode::Nearest,
            "bilinear" => ResampleMode::Bilinear,
            other => {
                return Err(GehiError::invalid_input(format!(
                    "Batch task line {line_no}: unknown resample mode '{other}' (expected nearest or bilinear)"
                )));
            }
        };

        let overwrite = spec.overwrite.unwrap_or(args.overwrite);
        let effective_max_tiles = spec.max_tiles.unwrap_or(args.max_tiles);
        let max_raster_bytes = spec
            .max_raster_mb
            .or(args.max_raster_mb)
            .map(|mb| mb.saturating_mul(1024 * 1024));

        let opts = DownloadOptions {
            target_date,
            match_policy,
            max_date_diff_days: spec.max_date_diff_days,
            fallback_levels,
            resample_mode,
            compression,
            jpeg_passthrough,
            alpha: spec.alpha.unwrap_or(args.alpha),
            clip_to_aoi: spec.clip_aoi.unwrap_or(args.clip_aoi),
            bigtiff: BigTiffMode::Auto,
            world_file: spec.world_file.unwrap_or(args.world_file),
            preview_png: spec.preview_png,
            preview_max_edge: spec.preview_max_edge.unwrap_or(1024).max(1),
            write_provenance: spec.provenance.unwrap_or(args.provenance),
            provenance_path: None,
            target_crs: spec.crs.or_else(|| args.crs.clone()),
            max_tiles: (effective_max_tiles > 0).then_some(effective_max_tiles),
            force_no_limit: effective_max_tiles == 0,
            overwrite,
            max_raster_bytes,
        };

        tasks.push(BatchDownloadTask {
            id: spec.id.unwrap_or_else(|| format!("task-{line_no}")),
            aoi,
            zoom: spec.zoom,
            out_path: spec.output,
            options: opts,
        });
    }

    Ok(tasks)
}
