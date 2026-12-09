use crate::commands::CommandExecution;
use crate::commands::args::{CliSource, GlobalArgs, PlanArgs};
use crate::commands::helpers::{
    build_engine_config, build_wayback_client, enforce_local_tile_budget,
    enforce_wayback_tile_budget, fail_early, parse_aoi_args, parse_target_date,
    select_wayback_release, validate_fallback,
};
use crate::output::{CommandOutput, PlanMultiSourceOutput, PlanWaybackOutput};
use gehi_core::provider::{WAYBACK_MAX_ZOOM, WaybackClient, aoi_to_xyz_tiles};
use gehi_core::{
    Aoi, DateMatchPolicy, DownloadOptions, GehiEngine, GehiError, MAX_LEVEL, PackedDate, Result,
};

const EST_WAYBACK_TILE_BYTES: u64 = 24_000;

pub async fn exec_plan(
    global: &GlobalArgs,
    args: &PlanArgs,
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

    // Enforce --max-tiles locally BEFORE touching the network.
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
        CliSource::All => {
            if let Err(e) = enforce_local_tile_budget(&aoi, args.zoom, args.max_tiles) {
                return fail_early(e, warnings);
            }
            if let Err(e) =
                enforce_wayback_tile_budget(&aoi, args.zoom.min(WAYBACK_MAX_ZOOM), args.max_tiles)
            {
                return fail_early(e, warnings);
            }
        }
    }

    let cfg = match build_engine_config(global, warnings, None, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };

    let opts = DownloadOptions {
        target_date,
        match_policy,
        max_date_diff_days: args.max_date_diff_days,
        fallback_levels: args.fallback_levels,
        max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
        force_no_limit: args.max_tiles == 0,
        ..DownloadOptions::default()
    };

    match args.source {
        CliSource::Google => {
            let engine = match GehiEngine::new(cfg) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let res = engine.plan_download(&aoi, args.zoom, &opts).await;
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());
            match res {
                Ok(plan) => {
                    add_plan_warnings(&plan, target_date, warnings);
                    CommandExecution {
                        result: Ok(CommandOutput::Plan(plan)),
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
            let client = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            match plan_wayback(
                &client,
                &aoi,
                args.zoom,
                target_date,
                match_policy,
                args.max_date_diff_days,
            )
            .await
            {
                Ok(plan) => CommandExecution {
                    result: Ok(CommandOutput::PlanWayback(plan)),
                    warnings: std::mem::take(warnings),
                    metrics: None,
                },
                Err(e) => fail_early(e, warnings),
            }
        }
        CliSource::All => {
            let engine = match GehiEngine::new(cfg.clone()) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let client = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            let wb_zoom = args.zoom.min(WAYBACK_MAX_ZOOM);
            let (g_res, w_res) = tokio::join!(
                engine.plan_download(&aoi, args.zoom, &opts),
                plan_wayback(
                    &client,
                    &aoi,
                    wb_zoom,
                    target_date,
                    match_policy,
                    args.max_date_diff_days
                )
            );
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());
            match (g_res, w_res) {
                (Ok(google), Ok(wayback)) => {
                    add_plan_warnings(&google, target_date, warnings);
                    CommandExecution {
                        result: Ok(CommandOutput::PlanMultiSource(Box::new(
                            PlanMultiSourceOutput {
                                source: "all".to_owned(),
                                google,
                                wayback,
                            },
                        ))),
                        warnings: std::mem::take(warnings),
                        metrics,
                    }
                }
                (Err(e), _) | (_, Err(e)) => CommandExecution {
                    result: Err(e),
                    warnings: std::mem::take(warnings),
                    metrics,
                },
            }
        }
    }
}

fn add_plan_warnings(
    plan: &gehi_core::DownloadPlan,
    target_date: Option<PackedDate>,
    warnings: &mut Vec<String>,
) {
    if plan.missing_tiles > 0 {
        warnings.push(format!(
            "{}/{} tiles have no matching imagery for the requested date/policy.",
            plan.missing_tiles, plan.total_tiles
        ));
    }
    if plan.resolved_tiles > 0 && plan.exact_date_ratio < 1.0 && target_date.is_some() {
        warnings.push(format!(
            "Only {:.1}% of resolved tiles match the exact target date (actual dates: {}).",
            plan.exact_date_ratio * 100.0,
            plan.actual_dates.join(", ")
        ));
    }
}

async fn plan_wayback(
    client: &WaybackClient,
    aoi: &Aoi,
    zoom: u8,
    target_date: Option<PackedDate>,
    policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
) -> Result<PlanWaybackOutput> {
    let tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    let releases = client.fetch_releases(false).await?;
    let rel = select_wayback_release(&releases, target_date, policy, max_date_diff_days)?;

    let (min_x, max_x, min_y, max_y) = tiles.iter().fold(
        (u32::MAX, 0u32, u32::MAX, 0u32),
        |(mnx, mxx, mny, mxy), t| (mnx.min(t.x), mxx.max(t.x), mny.min(t.y), mxy.max(t.y)),
    );
    let cols = if tiles.is_empty() {
        0
    } else {
        max_x - min_x + 1
    };
    let rows = if tiles.is_empty() {
        0
    } else {
        max_y - min_y + 1
    };

    Ok(PlanWaybackOutput {
        source: "wayback".to_owned(),
        zoom,
        target_date: target_date.map(|d| d.to_iso()),
        matched_release_num: rel.release_num,
        matched_release_date: rel.release_date.to_iso(),
        matched_item_title: rel.item_title.clone(),
        total_tiles: tiles.len(),
        estimated_bytes: (tiles.len() as u64).saturating_mul(EST_WAYBACK_TILE_BYTES),
        raster_width: cols.saturating_mul(256),
        raster_height: rows.saturating_mul(256),
        bounds: aoi.bounds(),
        crs: "EPSG:3857".to_owned(),
    })
}
