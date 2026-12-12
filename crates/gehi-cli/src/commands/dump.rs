use crate::commands::CommandExecution;
use crate::commands::args::{CliSource, DumpArgs, GlobalArgs};
use crate::commands::helpers::{
    build_engine_config, build_wayback_client, enforce_local_tile_budget, fail_early,
    parse_aoi_args, parse_target_date, select_wayback_release, validate_fallback,
    validate_template_safety, write_json_atomic,
};
use crate::output::{CommandOutput, build_progress_callback, resolve_progress_mode};
use gehi_core::provider::{WAYBACK_MAX_ZOOM, aoi_to_xyz_tiles};
use gehi_core::{
    Aoi, DateMatchPolicy, DumpOptions, DumpReport, GehiEngine, GehiError, MAX_LEVEL, PackedDate,
    ResolveOptions, Result,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub async fn exec_dump(
    global: &GlobalArgs,
    args: &DumpArgs,
    cancel: Arc<AtomicBool>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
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
    if let Err(e) = validate_fallback(args.fallback_levels) {
        return fail_early(e, warnings);
    }
    let target_date = match parse_target_date(&args.date) {
        Ok(d) => d,
        Err(e) => return fail_early(e, warnings),
    };
    let match_policy = match DateMatchPolicy::parse_str(&args.match_policy) {
        Ok(p) => p,
        Err(e) => return fail_early(e, warnings),
    };
    if args.format_template.trim().is_empty() {
        return fail_early(
            GehiError::invalid_input("--format-template cannot be empty"),
            warnings,
        );
    }
    if let Err(e) = validate_template_safety(&args.format_template) {
        return fail_early(e, warnings);
    }

    if args.source == CliSource::All {
        return fail_early(
            GehiError::invalid_input(
                "gehi dump requires a single --source ('google' or 'wayback'), not 'all'",
            ),
            warnings,
        );
    }

    if args.source == CliSource::Wayback {
        if args.zoom > WAYBACK_MAX_ZOOM {
            return fail_early(
                GehiError::invalid_input(format!(
                    "Wayback zoom level {} exceeds WAYBACK_MAX_ZOOM ({WAYBACK_MAX_ZOOM})",
                    args.zoom
                )),
                warnings,
            );
        }
        if args.max_tiles > 0 {
            let xyz = match aoi_to_xyz_tiles(&aoi, args.zoom) {
                Ok(t) => t,
                Err(e) => return fail_early(e, warnings),
            };
            if xyz.len() > args.max_tiles {
                return fail_early(
                    GehiError::budget_exceeded(format!(
                        "Wayback dump requires {} tiles at zoom {}, exceeding --max-tiles ({})",
                        xyz.len(),
                        args.zoom,
                        args.max_tiles
                    )),
                    warnings,
                );
            }
        }
        let cfg = match build_engine_config(global, warnings, None, None) {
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
            target_date,
            match_policy,
            args.max_date_diff_days,
        ) {
            Ok(r) => r,
            Err(e) => return fail_early(e, warnings),
        };
        let tmpl = if args.format_template.trim() == "{z}/{col}/{row}.jpg" {
            "{z}/{x}/{y}.jpg"
        } else {
            args.format_template.as_str()
        };
        return match client
            .dump_tiles(
                &aoi,
                args.zoom,
                rel,
                &args.output,
                Some(tmpl),
                !args.no_manifest,
                (args.max_tiles > 0).then_some(args.max_tiles),
            )
            .await
        {
            Ok(report) => {
                if report.missing_tiles > 0 {
                    warnings.push(format!(
                        "{}/{} Wayback tiles were missing or unavailable during dump.",
                        report.missing_tiles, report.total_tiles
                    ));
                }
                CommandExecution {
                    result: Ok(CommandOutput::Dump(report)),
                    warnings: std::mem::take(warnings),
                    metrics: None,
                }
            }
            Err(e) => fail_early(e, warnings),
        };
    }

    // Enforce --max-tiles locally BEFORE touching the network.
    if let Err(e) = enforce_local_tile_budget(&aoi, args.zoom, args.max_tiles) {
        return fail_early(e, warnings);
    }

    let cfg = match build_engine_config(global, warnings, None, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };
    let engine = match GehiEngine::new(cfg) {
        Ok(e) => e,
        Err(e) => return fail_early(e, warnings),
    };

    let progress = build_progress_callback(resolve_progress_mode(global.progress));

    let res = if args.format_template.trim() == "{z}/{col}/{row}.jpg" {
        let opts = DumpOptions {
            target_date,
            match_policy,
            max_date_diff_days: args.max_date_diff_days,
            fallback_levels: args.fallback_levels,
            max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
            force_no_limit: args.max_tiles == 0,
            write_manifest: !args.no_manifest,
        };
        engine
            .dump_tiles(&aoi, args.zoom, &args.output, &opts, Some(cancel), progress)
            .await
    } else {
        dump_with_custom_template(&engine, &aoi, args, target_date, match_policy, cancel).await
    };

    let metrics = Some(engine.metrics());
    match res {
        Ok(report) => {
            if report.missing_tiles > 0 {
                warnings.push(format!(
                    "{}/{} tiles were missing or unavailable during dump.",
                    report.missing_tiles, report.total_tiles
                ));
            }
            CommandExecution {
                result: Ok(CommandOutput::Dump(report)),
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

async fn dump_with_custom_template(
    engine: &GehiEngine,
    aoi: &Aoi,
    args: &DumpArgs,
    target_date: Option<PackedDate>,
    match_policy: DateMatchPolicy,
    cancel: Arc<AtomicBool>,
) -> Result<DumpReport> {
    let started = Instant::now();
    if cancel.load(Ordering::Relaxed) {
        return Err(GehiError::cancelled("Dump cancelled by caller"));
    }

    let resolve_opts = ResolveOptions {
        target_date,
        match_policy,
        max_date_diff_days: args.max_date_diff_days,
        fallback_levels: args.fallback_levels,
        max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
    };
    let plans = engine.resolve_tiles(aoi, args.zoom, &resolve_opts).await?;
    if cancel.load(Ordering::Relaxed) {
        engine.flush().await?;
        return Err(GehiError::cancelled("Dump cancelled by caller"));
    }

    std::fs::create_dir_all(&args.output)?;
    let fetched = engine.fetch_tiles(&plans, false).await?;

    let total_tiles = fetched.len();
    let mut written_tiles = 0usize;
    let mut cached_tiles = 0usize;
    let mut missing_tiles = 0usize;
    let mut bytes_written = 0u64;
    let mut manifest_entries = Vec::with_capacity(total_tiles);

    for item in &fetched {
        if cancel.load(Ordering::Relaxed) {
            engine.flush().await?;
            return Err(GehiError::cancelled("Dump cancelled by caller"));
        }
        if let Some(ref jpeg) = item.jpeg_bytes {
            let date_str = item
                .actual_record
                .as_ref()
                .map(|r| r.packed_date.to_iso())
                .unwrap_or_else(|| "unknown".to_owned());
            let epoch_str = item
                .actual_record
                .as_ref()
                .map(|r| r.epoch.to_string())
                .unwrap_or_else(|| "0".to_owned());
            let provider_str = item
                .actual_record
                .as_ref()
                .map(|r| r.provider.to_string())
                .unwrap_or_else(|| "0".to_owned());

            let rendered = args
                .format_template
                .replace("{z}", &item.plan.target_tile.level.to_string())
                .replace("{zoom}", &item.plan.target_tile.level.to_string())
                .replace("{col}", &item.plan.target_tile.col.to_string())
                .replace("{x}", &item.plan.target_tile.col.to_string())
                .replace("{row}", &item.plan.target_tile.row.to_string())
                .replace("{y}", &item.plan.target_tile.row.to_string())
                .replace("{path}", &item.plan.target_tile.path)
                .replace("{date}", &date_str)
                .replace("{epoch}", &epoch_str)
                .replace("{provider}", &provider_str);

            validate_template_safety(&rendered)?;
            let dest = args.output.join(&rendered);
            if let Some(parent) = dest.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dest, jpeg)?;
            written_tiles += 1;
            if item.from_cache {
                cached_tiles += 1;
            }
            bytes_written += jpeg.len() as u64;
            manifest_entries.push(serde_json::json!({
                "target_path": item.plan.target_tile.path,
                "got_path": item.plan.got_tile.as_ref().map(|t| t.path.as_str()),
                "row": item.plan.target_tile.row,
                "col": item.plan.target_tile.col,
                "level": item.plan.target_tile.level,
                "date": item.actual_record.as_ref().map(|r| r.packed_date.to_iso()),
                "epoch": item.actual_record.as_ref().map(|r| r.epoch),
                "provider": item.actual_record.as_ref().map(|r| r.provider),
                "file": rendered,
            }));
        } else {
            missing_tiles += 1;
        }
    }

    let manifest_path = if !args.no_manifest {
        let path = args.output.join("manifest.json");
        let manifest = serde_json::json!({
            "tool": "gehi",
            "version": env!("CARGO_PKG_VERSION"),
            "zoom": args.zoom,
            "total_tiles": total_tiles,
            "written_tiles": written_tiles,
            "missing_tiles": missing_tiles,
            "tiles": manifest_entries,
        });
        write_json_atomic(&path, &manifest)?;
        Some(path)
    } else {
        None
    };

    engine.flush().await?;

    Ok(DumpReport {
        out_dir: args.output.clone(),
        total_tiles,
        written_tiles,
        cached_tiles,
        missing_tiles,
        bytes_written,
        manifest_path,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
