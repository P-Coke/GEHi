mod manifest;
mod pack;

use crate::commands::CommandExecution;
use crate::commands::args::{BatchArgs, CliPackFormat, CliSource, GlobalArgs};
use crate::commands::catalog::query_wayback_catalog;
use crate::commands::helpers::{
    apply_cog_or_overviews, build_engine_config, build_wayback_client,
    check_download_outputs_overwrite, fail_early, resolve_compression, summarize_batch_results,
};
use crate::output::{CommandOutput, build_progress_callback, resolve_progress_mode};
use gehi_core::vector::read_features;
use gehi_core::{
    BatchOptions, CatalogOptions, DateMatchPolicy, DownloadOptions, FeatureSpec, GehiEngine,
    GehiError, ImagerySource, JobLedger, TaskLedgerStatus, compile_from_catalog_csv,
    compile_selection,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use manifest::{detect_is_catalog_csv, parse_jsonl_tasks, parse_rules_file};
use pack::{exec_batch_gpkg, exec_batch_mbtiles, exec_batch_wayback_tif, run_wayback_tif_tasks};

pub async fn exec_batch(
    global: &GlobalArgs,
    args: &BatchArgs,
    cancel: Arc<AtomicBool>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    if args.source == CliSource::All && args.pack != CliPackFormat::Tif {
        return fail_early(
            GehiError::invalid_input(
                "gehi batch --source all is only supported with --pack tif (gpkg/mbtiles require a single native CRS)",
            )
            .with_hint("Use --pack tif for mixed dual-source batches, or pass --source google / --source wayback for gpkg/mbtiles."),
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
            CliSource::All => {
                let engine = match GehiEngine::new(cfg.clone()) {
                    Ok(e) => e,
                    Err(e) => return fail_early(e, warnings),
                };
                let mut g_opts = cat_opts.clone();
                g_opts.source = ImagerySource::GoogleEarth;
                let mut cat = match engine.query_catalog(&features, &g_opts).await {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                let client = match build_wayback_client(&cfg) {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                let mut wb_opts = cat_opts.clone();
                wb_opts.source = ImagerySource::EsriWayback;
                let wb_cat = match query_wayback_catalog(&client, &features, &wb_opts).await {
                    Ok(c) => c,
                    Err(e) => return fail_early(e, warnings),
                };
                cat.merge(wb_cat);
                (cat, Some(engine))
            }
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

    // --pack tif: split tasks by per-task source so pure Google, pure Wayback, and mixed
    // dual-source (`--source all` or mixed catalog.csv/JSONL) all route cleanly!
    let has_wayback = tasks.iter().any(|t| t.source == ImagerySource::EsriWayback);
    let has_google = tasks.iter().any(|t| t.source != ImagerySource::EsriWayback);

    if args.source == CliSource::Wayback || (has_wayback && !has_google) {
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

    if !has_wayback {
        // Pure Google Earth -> GehiEngine's Global Flattened Batch Scheduler!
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

        return match res {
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
                            )
                            .await
                            {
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
                if let Some(ref stac_dir) = args.out_stac {
                    let stac_items: Vec<gehi_core::export::StacItemInput> = summary
                        .results
                        .iter()
                        .filter_map(|item| {
                            item.report.as_ref().map(|rep| {
                                gehi_core::export::StacItemInput::from_download_report(
                                    &item.id,
                                    rep,
                                    item.cog.is_some() && args.cog,
                                )
                            })
                        })
                        .collect();
                    match gehi_core::export::write_stac_collection(
                        "gehi-batch",
                        "GEHi Batch Imagery Collection",
                        "STAC 1.0.0 collection generated by gehi batch",
                        &stac_items,
                        stac_dir,
                        args.overwrite,
                    ) {
                        Ok(rep) => summary.stac_collection_path = Some(rep.collection_path),
                        Err(e) => {
                            warnings.push(format!("STAC collection export failed: {}", e.message))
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
        };
    }

    // Mixed dual-source GeoTIFF batch: dispatch Google and Wayback subsets independently and
    // merge results in original task order with a unified JobLedger and optional STAC Collection.
    let total_tasks = tasks.len();
    let mut google_indices = Vec::new();
    let mut google_tasks = Vec::new();
    let mut wayback_indices = Vec::new();
    let mut wayback_tasks = Vec::new();
    for (idx, task) in tasks.into_iter().enumerate() {
        if task.source == ImagerySource::EsriWayback {
            wayback_indices.push(idx);
            wayback_tasks.push(task);
        } else {
            google_indices.push(idx);
            google_tasks.push(task);
        }
    }

    let mut ordered: Vec<Option<crate::output::CliBatchTaskResult>> = vec![None; total_tasks];
    let mut metrics = None;

    if !google_tasks.is_empty() {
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
        let raw_results = match engine
            .download_batch_with_options(google_tasks, &batch_opts, Some(cancel), progress)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return CommandExecution {
                    result: Err(e),
                    warnings: std::mem::take(warnings),
                    metrics: Some(engine.metrics()),
                };
            }
        };
        metrics = Some(engine.metrics());
        let mut g_summary = summarize_batch_results(None, None, None, None, raw_results);
        if args.cog || args.overviews {
            for item in &mut g_summary.results {
                if item.ok && item.report.is_some() {
                    match apply_cog_or_overviews(
                        &item.out_path,
                        base_opts.compression,
                        base_opts.bigtiff,
                        args.cog,
                        args.overviews,
                    )
                    .await
                    {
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
        for (orig_idx, item) in google_indices.into_iter().zip(g_summary.results) {
            ordered[orig_idx] = Some(item);
        }
    }

    if !wayback_tasks.is_empty() {
        let wb_results = match run_wayback_tif_tasks(
            global,
            args,
            wayback_tasks,
            effective_job_dir.as_deref(),
            warnings,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => return fail_early(e, warnings),
        };
        for (orig_idx, item) in wayback_indices.into_iter().zip(wb_results) {
            ordered[orig_idx] = Some(item);
        }
    }

    let results: Vec<crate::output::CliBatchTaskResult> = ordered.into_iter().flatten().collect();
    let succeeded = results.iter().filter(|r| r.ok).count();
    let failed = results.len().saturating_sub(succeeded);
    let (failed_jsonl, failed_csv) = match effective_job_dir.as_ref() {
        Some(dir) => {
            if let Ok(led) = JobLedger::open(dir) {
                match led.write_failure_reports() {
                    Ok((j, c)) => (Some(j), Some(c)),
                    Err(_) => (None, None),
                }
            } else {
                (None, None)
            }
        }
        None => (None, None),
    };

    let stac_collection_path = if let Some(ref stac_dir) = args.out_stac {
        let stac_items: Vec<gehi_core::export::StacItemInput> = results
            .iter()
            .filter_map(|item| {
                if let Some(ref rep) = item.report {
                    Some(gehi_core::export::StacItemInput::from_download_report(
                        &item.id,
                        rep,
                        item.cog.is_some() && args.cog,
                    ))
                } else {
                    item.wayback_report.as_ref().map(|wrep| {
                        gehi_core::export::StacItemInput::from_wayback_report(
                            &item.id,
                            wrep,
                            item.cog.is_some() && args.cog,
                        )
                    })
                }
            })
            .collect();
        match gehi_core::export::write_stac_collection(
            "gehi-batch",
            "GEHi Dual-Source Batch Collection",
            "STAC 1.0.0 collection generated by gehi batch",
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

    if failed > 0 {
        warnings.push(format!(
            "{}/{} mixed dual-source batch tasks failed; inspect data.results for per-task errors.",
            failed,
            results.len()
        ));
    }

    CommandExecution {
        result: Ok(CommandOutput::Batch(crate::output::MultiDownloadOutput {
            out_dir: out_dir_opt,
            job_dir: effective_job_dir,
            failed_tasks_jsonl: failed_jsonl,
            failed_tasks_csv: failed_csv,
            stac_collection_path,
            total: results.len(),
            succeeded,
            failed,
            results,
        })),
        warnings: std::mem::take(warnings),
        metrics,
    }
}
