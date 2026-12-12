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
use pack::{exec_batch_gpkg, exec_batch_mbtiles, exec_batch_wayback_tif};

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
