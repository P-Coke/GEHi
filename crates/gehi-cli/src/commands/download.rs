use crate::commands::CommandExecution;
use crate::commands::args::{CliPackFormat, CliSource, DownloadArgs, GlobalArgs};
use crate::commands::helpers::{
    apply_cog_or_overviews, build_engine_config, build_wayback_client,
    check_download_outputs_overwrite, check_overwrite_safety, derive_multi_preview_path,
    enforce_local_tile_budget, enforce_wayback_tile_budget, fail_early, has_tiff_extension,
    pack_google_gpkg, pack_google_mbtiles, pack_wayback_gpkg, pack_wayback_mbtiles, parse_aoi_args,
    parse_date_list, resolve_compression, resolve_single_output_path, select_wayback_release,
    summarize_batch_results, validate_fallback,
};
use crate::output::{
    CliBatchTaskResult, CommandOutput, DownloadGpkgOutput, DownloadMbtilesOutput,
    DownloadSingleOutput, DownloadWaybackOutput, ErrorEnvelope, MultiDownloadOutput,
    build_progress_callback, resolve_progress_mode,
};
use gehi_core::provider::WAYBACK_MAX_ZOOM;
use gehi_core::{
    BatchDownloadTask, DateMatchPolicy, DownloadOptions, GehiEngine, GehiError, MAX_LEVEL,
    ResolveOptions,
};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub async fn exec_download(
    global: &GlobalArgs,
    args: &DownloadArgs,
    cancel: Arc<AtomicBool>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    if args.source == CliSource::All {
        return fail_early(
            GehiError::invalid_input(
                "gehi download requires a concrete --source ('google' or 'wayback'), not 'all'",
            )
            .with_hint("Use --source google or --source wayback for downloads."),
            warnings,
        );
    }

    let aoi = match parse_aoi_args(&args.aoi) {
        Ok(a) => a,
        Err(e) => return fail_early(e, warnings),
    };
    if args.zoom > MAX_LEVEL {
        return fail_early(
            GehiError::invalid_input(format!(
                "Zoom level {} exceeds MAX_LEVEL ({MAX_LEVEL})",
                args.zoom
            )),
            warnings,
        );
    }
    if args.source == CliSource::Wayback && args.zoom > WAYBACK_MAX_ZOOM {
        return fail_early(
            GehiError::invalid_input(format!(
                "Wayback zoom level {} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})",
                args.zoom
            )),
            warnings,
        );
    }
    if let Err(e) = validate_fallback(args.fallback_levels) {
        return fail_early(e, warnings);
    }
    let (compression, jpeg_passthrough) =
        match resolve_compression(args.compression, args.jpeg_quality) {
            Ok(c) => c,
            Err(e) => return fail_early(e, warnings),
        };
    let match_policy = match DateMatchPolicy::parse_str(&args.match_policy) {
        Ok(p) => p,
        Err(e) => return fail_early(e, warnings),
    };
    let date_specs = match parse_date_list(&args.date) {
        Ok(v) => v,
        Err(e) => return fail_early(e, warnings),
    };

    // Enforce --max-tiles locally BEFORE touching the network or filesystem.
    match args.source {
        CliSource::Google => {
            if let Err(e) = enforce_local_tile_budget(&aoi, args.zoom, args.max_tiles) {
                return fail_early(e, warnings);
            }
        }
        CliSource::Wayback => {
            if let Err(e) = enforce_wayback_tile_budget(&aoi, args.zoom, args.max_tiles) {
                return fail_early(e, warnings);
            }
        }
        CliSource::All => unreachable!(),
    }

    if let Some(mb) = args.max_raster_mb
        && mb == 0
    {
        return fail_early(
            GehiError::invalid_input("--max-raster-mb must be >= 1"),
            warnings,
        );
    }
    let max_raster_bytes = args.max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024));

    // Handle lossless GeoPackage (.gpkg) and MBTiles (.mbtiles) container packing.
    match args.pack {
        CliPackFormat::Gpkg => {
            let label = if date_specs.len() == 1 {
                date_specs[0].0.as_str()
            } else {
                "timeseries"
            };
            let out_path = resolve_single_output_path(&args.output, label, args.zoom, "gpkg");
            if let Err(e) = check_overwrite_safety(&out_path, args.overwrite) {
                return fail_early(e, warnings);
            }
            let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            return match args.source {
                CliSource::Google => {
                    let engine = match GehiEngine::new(cfg) {
                        Ok(e) => e,
                        Err(e) => return fail_early(e, warnings),
                    };
                    let res = pack_google_gpkg(
                        &engine,
                        &aoi,
                        args.zoom,
                        &date_specs,
                        match_policy,
                        args.max_date_diff_days,
                        args.fallback_levels,
                        (args.max_tiles > 0).then_some(args.max_tiles),
                        &out_path,
                        args.overwrite,
                    )
                    .await;
                    let _ = engine.flush().await;
                    let metrics = Some(engine.metrics());
                    match res {
                        Ok(report) => CommandExecution {
                            result: Ok(CommandOutput::DownloadGpkg(DownloadGpkgOutput {
                                source: "google".to_owned(),
                                pack: "gpkg".to_owned(),
                                report,
                            })),
                            warnings: std::mem::take(warnings),
                            metrics,
                        },
                        Err(e) => CommandExecution {
                            result: Err(e),
                            warnings: std::mem::take(warnings),
                            metrics,
                        },
                    }
                }
                CliSource::Wayback => {
                    let client = match build_wayback_client(&cfg) {
                        Ok(c) => c,
                        Err(e) => return fail_early(e, warnings),
                    };
                    let releases = match client.fetch_releases(false).await {
                        Ok(r) => r,
                        Err(e) => return fail_early(e, warnings),
                    };
                    let mut matched = Vec::with_capacity(date_specs.len());
                    for (_, target_date) in &date_specs {
                        match select_wayback_release(
                            &releases,
                            *target_date,
                            match_policy,
                            args.max_date_diff_days,
                        ) {
                            Ok(rel) => matched.push(rel),
                            Err(e) => return fail_early(e, warnings),
                        }
                    }
                    match pack_wayback_gpkg(
                        &client,
                        &aoi,
                        args.zoom,
                        &matched,
                        &out_path,
                        args.overwrite,
                    )
                    .await
                    {
                        Ok(report) => CommandExecution {
                            result: Ok(CommandOutput::DownloadGpkg(DownloadGpkgOutput {
                                source: "wayback".to_owned(),
                                pack: "gpkg".to_owned(),
                                report,
                            })),
                            warnings: std::mem::take(warnings),
                            metrics: None,
                        },
                        Err(e) => fail_early(e, warnings),
                    }
                }
                CliSource::All => unreachable!(),
            };
        }
        CliPackFormat::Mbtiles => {
            if date_specs.len() > 1 {
                return fail_early(
                    GehiError::invalid_input(
                        "MBTiles 1.3 stores a single tileset per file; pass a single --date or use --pack gpkg for multi-date packing",
                    ),
                    warnings,
                );
            }
            let (label, target_date) = &date_specs[0];
            let out_path = resolve_single_output_path(&args.output, label, args.zoom, "mbtiles");
            if let Err(e) = check_overwrite_safety(&out_path, args.overwrite) {
                return fail_early(e, warnings);
            }
            let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            let archive_name = out_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("gehi_imagery");

            return match args.source {
                CliSource::Google => {
                    let engine = match GehiEngine::new(cfg) {
                        Ok(e) => Arc::new(e),
                        Err(e) => return fail_early(e, warnings),
                    };
                    let resolve_opts = ResolveOptions {
                        target_date: *target_date,
                        match_policy,
                        max_date_diff_days: args.max_date_diff_days,
                        fallback_levels: args.fallback_levels,
                        max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
                    };
                    let res = pack_google_mbtiles(
                        Arc::clone(&engine),
                        &aoi,
                        args.zoom.min(WAYBACK_MAX_ZOOM),
                        &resolve_opts,
                        archive_name,
                        &out_path,
                        args.overwrite,
                    )
                    .await;
                    let _ = engine.flush().await;
                    let metrics = Some(engine.metrics());
                    match res {
                        Ok(report) => CommandExecution {
                            result: Ok(CommandOutput::DownloadMbtiles(DownloadMbtilesOutput {
                                source: "google".to_owned(),
                                pack: "mbtiles".to_owned(),
                                report,
                            })),
                            warnings: std::mem::take(warnings),
                            metrics,
                        },
                        Err(e) => CommandExecution {
                            result: Err(e),
                            warnings: std::mem::take(warnings),
                            metrics,
                        },
                    }
                }
                CliSource::Wayback => {
                    let client = match build_wayback_client(&cfg) {
                        Ok(c) => c,
                        Err(e) => return fail_early(e, warnings),
                    };
                    let releases = match client.fetch_releases(false).await {
                        Ok(r) => r,
                        Err(e) => return fail_early(e, warnings),
                    };
                    let rel = match select_wayback_release(
                        &releases,
                        *target_date,
                        match_policy,
                        args.max_date_diff_days,
                    ) {
                        Ok(r) => r,
                        Err(e) => return fail_early(e, warnings),
                    };
                    match pack_wayback_mbtiles(
                        &client,
                        &aoi,
                        args.zoom,
                        rel,
                        archive_name,
                        &out_path,
                        args.overwrite,
                    )
                    .await
                    {
                        Ok(report) => CommandExecution {
                            result: Ok(CommandOutput::DownloadMbtiles(DownloadMbtilesOutput {
                                source: "wayback".to_owned(),
                                pack: "mbtiles".to_owned(),
                                report,
                            })),
                            warnings: std::mem::take(warnings),
                            metrics: None,
                        },
                        Err(e) => fail_early(e, warnings),
                    }
                }
                CliSource::All => unreachable!(),
            };
        }
        CliPackFormat::Tif => {}
    }

    // GeoTIFF path (--pack tif)
    let alpha = args.alpha && !args.no_alpha;
    let base_opts = DownloadOptions {
        target_date: None,
        match_policy,
        max_date_diff_days: args.max_date_diff_days,
        fallback_levels: args.fallback_levels,
        resample_mode: args.resample.into(),
        compression,
        jpeg_passthrough: jpeg_passthrough && !args.overviews && !args.cog,
        alpha,
        clip_to_aoi: args.clip_aoi,
        bigtiff: args.bigtiff.into(),
        world_file: args.world_file,
        preview_png: args.preview_png.clone(),
        preview_max_edge: args.preview_max_edge.max(1),
        write_provenance: args.provenance,
        provenance_path: None,
        target_crs: args.crs.clone(),
        max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
        force_no_limit: args.max_tiles == 0,
        overwrite: args.overwrite,
        max_raster_bytes,
    };

    if args.source == CliSource::Wayback {
        return exec_download_wayback_tif(global, args, &aoi, &date_specs, &base_opts, warnings)
            .await;
    }

    // Google Earth GeoTIFF download
    if date_specs.len() == 1 {
        let (label, target_date) = &date_specs[0];
        let out_path = resolve_single_output_path(&args.output, label, args.zoom, "tif");
        let mut opts = base_opts;
        opts.target_date = *target_date;

        if let Err(e) = check_download_outputs_overwrite(&out_path, &opts) {
            return fail_early(e, warnings);
        }

        let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
            Ok(c) => c,
            Err(e) => return fail_early(e, warnings),
        };
        let engine = match GehiEngine::new(cfg) {
            Ok(e) => e,
            Err(e) => return fail_early(e, warnings),
        };

        let progress = build_progress_callback(resolve_progress_mode(global.progress));
        let res = engine
            .download_geotiff(&aoi, args.zoom, &out_path, &opts, Some(cancel), progress)
            .await;
        let metrics = Some(engine.metrics());

        return match res {
            Ok(report) => {
                if report.missing_tiles > 0 {
                    warnings.push(format!(
                        "{}/{} tiles were missing or unavailable during download.",
                        report.missing_tiles, report.total_tiles
                    ));
                }
                if report.resolved_tiles > 0
                    && report.exact_date_ratio < 1.0
                    && opts.target_date.is_some()
                {
                    warnings.push(format!(
                        "Exact date coverage is {:.1}% (actual dates: {}).",
                        report.exact_date_ratio * 100.0,
                        report.actual_dates.join(", ")
                    ));
                }
                let cog = match apply_cog_or_overviews(
                    &report.out_path,
                    opts.compression,
                    opts.bigtiff,
                    args.cog,
                    args.overviews,
                )
                .await
                {
                    Ok(c) => c,
                    Err(e) => {
                        return CommandExecution {
                            result: Err(e),
                            warnings: std::mem::take(warnings),
                            metrics,
                        };
                    }
                };
                CommandExecution {
                    result: Ok(CommandOutput::DownloadSingle(Box::new(
                        DownloadSingleOutput { report, cog },
                    ))),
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

    // Multi-date Google Earth GeoTIFF download into -o directory
    if args.output.is_file() || has_tiff_extension(&args.output) {
        return fail_early(
            GehiError::invalid_input(format!(
                "Multi-date download ({} dates) requires --output to be a directory, got '{}'",
                date_specs.len(),
                args.output.display()
            ))
            .with_hint("Pass a directory path to -o/--output, e.g. -o ./timeseries/"),
            warnings,
        );
    }

    let mut tasks = Vec::with_capacity(date_specs.len());
    for (label, target_date) in &date_specs {
        let out_path = args.output.join(format!("{}_z{}.tif", label, args.zoom));
        let mut opts = base_opts.clone();
        opts.target_date = *target_date;
        if let Some(ref preview_base) = args.preview_png {
            opts.preview_png = Some(derive_multi_preview_path(preview_base, label, args.zoom));
        }
        if let Err(e) = check_download_outputs_overwrite(&out_path, &opts) {
            return fail_early(e, warnings);
        }
        tasks.push(BatchDownloadTask {
            id: label.clone(),
            aoi: aoi.clone(),
            zoom: args.zoom,
            out_path,
            options: opts,
        });
    }

    let cfg = match build_engine_config(global, warnings, None, args.max_raster_mb) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };
    let engine = match GehiEngine::new(cfg) {
        Ok(e) => e,
        Err(e) => return fail_early(e, warnings),
    };

    let progress = build_progress_callback(resolve_progress_mode(global.progress));
    let res = engine.download_batch(tasks, Some(cancel), progress).await;
    let metrics = Some(engine.metrics());

    match res {
        Ok(raw_results) => {
            let mut summary =
                summarize_batch_results(Some(args.output.clone()), None, None, None, raw_results);
            if args.cog || args.overviews {
                for item in &mut summary.results {
                    if item.ok {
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
                    "{}/{} date downloads failed; inspect data.results for per-date errors.",
                    summary.failed, summary.total
                ));
            }
            CommandExecution {
                result: Ok(CommandOutput::DownloadMulti(summary)),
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

async fn exec_download_wayback_tif(
    global: &GlobalArgs,
    args: &DownloadArgs,
    aoi: &gehi_core::Aoi,
    date_specs: &[(String, Option<gehi_core::PackedDate>)],
    base_opts: &DownloadOptions,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    if date_specs.len() == 1 {
        let (label, target_date) = &date_specs[0];
        let out_path = resolve_single_output_path(&args.output, label, args.zoom, "tif");
        if let Err(e) = check_download_outputs_overwrite(&out_path, base_opts) {
            return fail_early(e, warnings);
        }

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
        let rel = match select_wayback_release(
            &releases,
            *target_date,
            base_opts.match_policy,
            base_opts.max_date_diff_days,
        ) {
            Ok(r) => r,
            Err(e) => return fail_early(e, warnings),
        };
        let report = match client
            .download_geotiff(
                aoi,
                args.zoom,
                rel,
                &out_path,
                base_opts.compression,
                base_opts.alpha,
                base_opts.clip_to_aoi,
                args.overwrite,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return fail_early(e, warnings),
        };
        let cog = match apply_cog_or_overviews(
            &report.path,
            base_opts.compression,
            base_opts.bigtiff,
            args.cog,
            args.overviews,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => return fail_early(e, warnings),
        };
        return CommandExecution {
            result: Ok(CommandOutput::DownloadWayback(Box::new(
                DownloadWaybackOutput {
                    source: "wayback".to_owned(),
                    report,
                    cog,
                },
            ))),
            warnings: std::mem::take(warnings),
            metrics: None,
        };
    }

    // Multi-date Wayback GeoTIFF download into -o directory
    if args.output.is_file() || has_tiff_extension(&args.output) {
        return fail_early(
            GehiError::invalid_input(format!(
                "Multi-date download ({} dates) requires --output to be a directory, got '{}'",
                date_specs.len(),
                args.output.display()
            )),
            warnings,
        );
    }

    for (label, _) in date_specs {
        let out_path = args.output.join(format!("{}_z{}.tif", label, args.zoom));
        if let Err(e) = check_download_outputs_overwrite(&out_path, base_opts) {
            return fail_early(e, warnings);
        }
    }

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

    let mut results = Vec::with_capacity(date_specs.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for (label, target_date) in date_specs {
        let out_path = args.output.join(format!("{}_z{}.tif", label, args.zoom));
        let rel = match select_wayback_release(
            &releases,
            *target_date,
            base_opts.match_policy,
            base_opts.max_date_diff_days,
        ) {
            Ok(r) => r,
            Err(e) => {
                failed += 1;
                results.push(CliBatchTaskResult {
                    id: label.clone(),
                    ok: false,
                    out_path,
                    report: None,
                    wayback_report: None,
                    gpkg_report: None,
                    mbtiles_report: None,
                    cog: None,
                    error: Some(ErrorEnvelope::from(&e)),
                });
                continue;
            }
        };
        match client
            .download_geotiff(
                aoi,
                args.zoom,
                rel,
                &out_path,
                base_opts.compression,
                base_opts.alpha,
                base_opts.clip_to_aoi,
                args.overwrite,
            )
            .await
        {
            Ok(wrep) => {
                let cog = apply_cog_or_overviews(
                    &wrep.path,
                    base_opts.compression,
                    base_opts.bigtiff,
                    args.cog,
                    args.overviews,
                )
                .await
                .ok()
                .flatten();
                succeeded += 1;
                results.push(CliBatchTaskResult {
                    id: label.clone(),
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
                failed += 1;
                results.push(CliBatchTaskResult {
                    id: label.clone(),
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

    CommandExecution {
        result: Ok(CommandOutput::DownloadMulti(MultiDownloadOutput {
            out_dir: Some(args.output.clone()),
            job_dir: None,
            failed_tasks_jsonl: None,
            failed_tasks_csv: None,
            total: results.len(),
            succeeded,
            failed,
            results,
        })),
        warnings: std::mem::take(warnings),
        metrics: None,
    }
}
