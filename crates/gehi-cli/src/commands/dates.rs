use crate::commands::CommandExecution;
use crate::commands::args::{AoiArgs, CliSource, DatesArgs, GlobalArgs};
use crate::commands::helpers::{
    build_engine_config, build_wayback_client, date_in_range, fail_early, parse_aoi_args,
    parse_point, validate_fallback, write_json_atomic,
};
use crate::output::{
    CommandOutput, DatesAoiOutput, DatesPointOutput, DatesUnifiedOutput, DatesWaybackOutput,
    UnifiedDateRecord,
};
use gehi_core::provider::WAYBACK_MAX_ZOOM;
use gehi_core::{AvailabilityOptions, GehiEngine, GehiError, MAX_LEVEL, PackedDate};
use std::collections::BTreeSet;

pub async fn exec_dates(
    global: &GlobalArgs,
    args: &DatesArgs,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let target_count = usize::from(args.point.is_some())
        + usize::from(args.bbox.is_some())
        + usize::from(args.aoi.is_some())
        + usize::from(args.wkt.is_some());
    if target_count == 0 {
        return fail_early(
            GehiError::invalid_input("One of --point, --bbox, --aoi, or --wkt is required"),
            warnings,
        );
    }
    if target_count > 1 {
        return fail_early(
            GehiError::invalid_input("Specify exactly one of --point, --bbox, --aoi, or --wkt"),
            warnings,
        );
    }

    if let Err(e) = validate_fallback(args.fallback_levels) {
        return fail_early(e, warnings);
    }
    if !args.min_coverage.is_finite() || !(0.0..=1.0).contains(&args.min_coverage) {
        return fail_early(
            GehiError::invalid_input(format!(
                "--min-coverage must be in [0.0, 1.0], got {}",
                args.min_coverage
            )),
            warnings,
        );
    }

    let start_date = match args.from.as_deref() {
        Some(s) => match PackedDate::parse_iso(s) {
            Ok(d) => Some(d),
            Err(e) => return fail_early(e, warnings),
        },
        None => None,
    };
    let end_date = match args.to.as_deref() {
        Some(s) => match PackedDate::parse_iso(s) {
            Ok(d) => Some(d),
            Err(e) => return fail_early(e, warnings),
        },
        None => None,
    };
    if let (Some(from), Some(to)) = (start_date, end_date)
        && from > to
    {
        return fail_early(
            GehiError::invalid_input(format!(
                "--from ({}) cannot be later than --to ({})",
                from.to_iso(),
                to.to_iso()
            )),
            warnings,
        );
    }

    if let Some(ref pt_str) = args.point {
        return exec_dates_point(global, args, pt_str, start_date, end_date, warnings).await;
    }

    exec_dates_aoi(global, args, start_date, end_date, warnings).await
}

async fn exec_dates_point(
    global: &GlobalArgs,
    args: &DatesArgs,
    pt_str: &str,
    start_date: Option<PackedDate>,
    end_date: Option<PackedDate>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let (lon, lat) = match parse_point(pt_str) {
        Ok(v) => v,
        Err(e) => return fail_early(e, warnings),
    };
    let (min_z, max_z) = match (args.zoom, args.min_zoom, args.max_zoom) {
        (Some(z), None, None) => (z, z),
        (Some(_), _, _) => {
            return fail_early(
                GehiError::invalid_input("Cannot combine -z/--zoom with --min-zoom or --max-zoom"),
                warnings,
            );
        }
        (None, min_opt, max_opt) => {
            let min_z = min_opt.unwrap_or(14);
            let max_z = max_opt.unwrap_or_else(|| min_z.clamp(19, MAX_LEVEL));
            (min_z, max_z)
        }
    };
    if min_z > max_z || max_z > MAX_LEVEL {
        return fail_early(
            GehiError::invalid_input(format!(
                "Invalid zoom range min_zoom={min_z}, max_zoom={max_z} (valid: 0..={MAX_LEVEL})"
            )),
            warnings,
        );
    }

    let cfg = match build_engine_config(global, warnings, None, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };

    match args.source {
        CliSource::Google => {
            let engine = match GehiEngine::new(cfg) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let res = engine
                .query_point(lon, lat, min_z, max_z, args.fallback_levels)
                .await;
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());

            match res {
                Ok(mut point_res) => {
                    filter_point_dates(&mut point_res, start_date, end_date);
                    let geojson_path = match write_point_geojson(
                        args.out_geojson.as_deref(),
                        lon,
                        lat,
                        min_z,
                        max_z,
                        &point_res.all_dates,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            return CommandExecution {
                                result: Err(e),
                                warnings: std::mem::take(warnings),
                                metrics,
                            };
                        }
                    };
                    CommandExecution {
                        result: Ok(CommandOutput::DatesPoint(DatesPointOutput {
                            point: point_res,
                            geojson_path,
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
            let wb_zoom = args.zoom.unwrap_or_else(|| max_z.min(WAYBACK_MAX_ZOOM));
            if wb_zoom > WAYBACK_MAX_ZOOM {
                return fail_early(
                    GehiError::invalid_input(format!(
                        "Wayback zoom level {wb_zoom} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
                    )),
                    warnings,
                );
            }
            let client = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            let mut releases = match client.query_local_changes(lon, lat, wb_zoom).await {
                Ok(r) => r,
                Err(e) => return fail_early(e, warnings),
            };
            releases.retain(|r| date_in_range(r.release_date, start_date, end_date));
            let all_dates: Vec<String> = releases
                .iter()
                .map(|r| r.release_date.to_iso())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let geojson_path = match write_point_geojson(
                args.out_geojson.as_deref(),
                lon,
                lat,
                wb_zoom,
                wb_zoom,
                &all_dates,
            ) {
                Ok(p) => p,
                Err(e) => return fail_early(e, warnings),
            };
            CommandExecution {
                result: Ok(CommandOutput::DatesWayback(DatesWaybackOutput {
                    source: "wayback".to_owned(),
                    zoom: wb_zoom,
                    point: Some([lon, lat]),
                    bounds: None,
                    all_dates,
                    releases,
                    dates: Vec::new(),
                    geojson_path,
                })),
                warnings: std::mem::take(warnings),
                metrics: None,
            }
        }
        CliSource::All => {
            let wb_zoom = args.zoom.unwrap_or_else(|| max_z.min(WAYBACK_MAX_ZOOM));
            let engine = match GehiEngine::new(cfg.clone()) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let wayback = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };

            let (g_res, w_res) = tokio::join!(
                engine.query_point(lon, lat, min_z, max_z, args.fallback_levels),
                wayback.query_local_changes(lon, lat, wb_zoom)
            );
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());

            let mut g_point = match g_res {
                Ok(p) => p,
                Err(e) => {
                    return CommandExecution {
                        result: Err(e),
                        warnings: std::mem::take(warnings),
                        metrics,
                    };
                }
            };
            filter_point_dates(&mut g_point, start_date, end_date);

            let mut w_releases = match w_res {
                Ok(r) => r,
                Err(e) => {
                    warnings.push(format!("Esri Wayback query failed: {}", e.message));
                    Vec::new()
                }
            };
            w_releases.retain(|r| date_in_range(r.release_date, start_date, end_date));

            let mut all_dates_set = BTreeSet::new();
            let mut records = Vec::new();
            for d in &g_point.all_dates {
                all_dates_set.insert(d.clone());
                records.push(UnifiedDateRecord {
                    source: "google_earth".to_owned(),
                    date: d.clone(),
                    coverage_ratio: None,
                    tile_count: None,
                    release_num: None,
                    item_title: None,
                    providers: Vec::new(),
                });
            }
            for rel in &w_releases {
                let d = rel.release_date.to_iso();
                all_dates_set.insert(d.clone());
                records.push(UnifiedDateRecord {
                    source: "esri_wayback".to_owned(),
                    date: d,
                    coverage_ratio: None,
                    tile_count: None,
                    release_num: Some(rel.release_num),
                    item_title: Some(rel.item_title.clone()),
                    providers: Vec::new(),
                });
            }
            records.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.source.cmp(&b.source)));
            let all_dates: Vec<String> = all_dates_set.into_iter().collect();

            let geojson_path = match write_point_geojson(
                args.out_geojson.as_deref(),
                lon,
                lat,
                min_z,
                max_z,
                &all_dates,
            ) {
                Ok(p) => p,
                Err(e) => {
                    return CommandExecution {
                        result: Err(e),
                        warnings: std::mem::take(warnings),
                        metrics,
                    };
                }
            };

            CommandExecution {
                result: Ok(CommandOutput::DatesUnified(DatesUnifiedOutput {
                    source: "all".to_owned(),
                    zoom: args.zoom,
                    all_dates,
                    records,
                    google_point: Some(g_point),
                    google_aoi: None,
                    wayback_releases: w_releases,
                    wayback_dates: Vec::new(),
                    geojson_path,
                })),
                warnings: std::mem::take(warnings),
                metrics,
            }
        }
    }
}

async fn exec_dates_aoi(
    global: &GlobalArgs,
    args: &DatesArgs,
    start_date: Option<PackedDate>,
    end_date: Option<PackedDate>,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let aoi_args = AoiArgs {
        bbox: args.bbox.clone(),
        aoi: args.aoi.clone(),
        wkt: args.wkt.clone(),
        id_field: args.id_field.clone(),
    };
    let aoi = match parse_aoi_args(&aoi_args) {
        Ok(a) => a,
        Err(e) => return fail_early(e, warnings),
    };
    let zoom = match (args.zoom, args.min_zoom, args.max_zoom) {
        (Some(z), _, _) => z,
        (None, Some(z1), Some(z2)) if z1 == z2 => z1,
        (None, Some(z), None) | (None, None, Some(z)) => z,
        _ => {
            return fail_early(
                GehiError::invalid_input("AOI dates query requires -z/--zoom <ZOOM> (e.g. -z 16)"),
                warnings,
            );
        }
    };
    if zoom > MAX_LEVEL {
        return fail_early(
            GehiError::invalid_input(format!("Zoom level {zoom} exceeds MAX_LEVEL ({MAX_LEVEL})")),
            warnings,
        );
    }

    let cfg = match build_engine_config(global, warnings, None, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };

    match args.source {
        CliSource::Google => {
            let engine = match GehiEngine::new(cfg) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let avail_opts = AvailabilityOptions {
                fallback_levels: args.fallback_levels,
                include_geojson: args.out_geojson.is_some(),
                start_date,
                end_date,
            };
            let res = engine.query_availability(&aoi, zoom, &avail_opts).await;
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());

            match res {
                Ok(mut avail) => {
                    if args.min_coverage > 0.0 {
                        avail
                            .dates
                            .retain(|d| d.coverage_ratio + f64::EPSILON >= args.min_coverage);
                    }
                    let geojson_path = if let Some(ref out_path) = args.out_geojson {
                        if let Some(gj) = avail.geojson.take()
                            && let Err(e) = write_json_atomic(out_path, &gj)
                        {
                            return CommandExecution {
                                result: Err(e),
                                warnings: std::mem::take(warnings),
                                metrics,
                            };
                        }
                        Some(out_path.clone())
                    } else {
                        None
                    };
                    CommandExecution {
                        result: Ok(CommandOutput::DatesAoi(DatesAoiOutput {
                            availability: avail,
                            geojson_path,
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
            if zoom > WAYBACK_MAX_ZOOM {
                return fail_early(
                    GehiError::invalid_input(format!(
                        "Wayback zoom level {zoom} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
                    )),
                    warnings,
                );
            }
            let client = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            let mut dates = match client
                .query_aoi_availability(&aoi, zoom, start_date, end_date)
                .await
            {
                Ok(d) => d,
                Err(e) => return fail_early(e, warnings),
            };
            if args.min_coverage > 0.0 {
                dates.retain(|d| d.coverage_ratio + f64::EPSILON >= args.min_coverage);
            }
            let all_dates: Vec<String> = dates
                .iter()
                .map(|d| d.release_date.to_iso())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let bounds = aoi.bounds();
            let geojson_path = if let Some(ref out_path) = args.out_geojson {
                let fc = serde_json::json!({
                    "type": "FeatureCollection",
                    "features": [{
                        "type": "Feature",
                        "geometry": {
                            "type": "Polygon",
                            "coordinates": [[
                                [bounds.west, bounds.south],
                                [bounds.east, bounds.south],
                                [bounds.east, bounds.north],
                                [bounds.west, bounds.north],
                                [bounds.west, bounds.south]
                            ]]
                        },
                        "properties": {
                            "source": "esri_wayback",
                            "zoom": zoom,
                            "dates": all_dates
                        }
                    }]
                });
                if let Err(e) = write_json_atomic(out_path, &fc) {
                    return fail_early(e, warnings);
                }
                Some(out_path.clone())
            } else {
                None
            };
            CommandExecution {
                result: Ok(CommandOutput::DatesWayback(DatesWaybackOutput {
                    source: "wayback".to_owned(),
                    zoom,
                    point: None,
                    bounds: Some(bounds),
                    all_dates,
                    releases: Vec::new(),
                    dates,
                    geojson_path,
                })),
                warnings: std::mem::take(warnings),
                metrics: None,
            }
        }
        CliSource::All => {
            let wb_zoom = zoom.min(WAYBACK_MAX_ZOOM);
            let engine = match GehiEngine::new(cfg.clone()) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let wayback = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            let avail_opts = AvailabilityOptions {
                fallback_levels: args.fallback_levels,
                include_geojson: args.out_geojson.is_some(),
                start_date,
                end_date,
            };

            let (g_res, w_res) = tokio::join!(
                engine.query_availability(&aoi, zoom, &avail_opts),
                wayback.query_aoi_availability(&aoi, wb_zoom, start_date, end_date)
            );
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());

            let mut avail = match g_res {
                Ok(a) => a,
                Err(e) => {
                    return CommandExecution {
                        result: Err(e),
                        warnings: std::mem::take(warnings),
                        metrics,
                    };
                }
            };
            if args.min_coverage > 0.0 {
                avail
                    .dates
                    .retain(|d| d.coverage_ratio + f64::EPSILON >= args.min_coverage);
            }

            let mut w_dates = match w_res {
                Ok(d) => d,
                Err(e) => {
                    warnings.push(format!("Esri Wayback query failed: {}", e.message));
                    Vec::new()
                }
            };
            if args.min_coverage > 0.0 {
                w_dates.retain(|d| d.coverage_ratio + f64::EPSILON >= args.min_coverage);
            }

            let geojson_path = if let Some(ref out_path) = args.out_geojson {
                if let Some(gj) = avail.geojson.take()
                    && let Err(e) = write_json_atomic(out_path, &gj)
                {
                    return CommandExecution {
                        result: Err(e),
                        warnings: std::mem::take(warnings),
                        metrics,
                    };
                }
                Some(out_path.clone())
            } else {
                None
            };

            let mut all_dates_set = BTreeSet::new();
            let mut records = Vec::new();
            for d in &avail.dates {
                all_dates_set.insert(d.date.clone());
                records.push(UnifiedDateRecord {
                    source: "google_earth".to_owned(),
                    date: d.date.clone(),
                    coverage_ratio: Some(d.coverage_ratio),
                    tile_count: Some(d.tile_count),
                    release_num: None,
                    item_title: None,
                    providers: d.providers.clone(),
                });
            }
            for w in &w_dates {
                let date_iso = w.release_date.to_iso();
                all_dates_set.insert(date_iso.clone());
                records.push(UnifiedDateRecord {
                    source: "esri_wayback".to_owned(),
                    date: date_iso,
                    coverage_ratio: Some(w.coverage_ratio),
                    tile_count: Some(w.changed_tiles),
                    release_num: Some(w.release_num),
                    item_title: Some(w.item_title.clone()),
                    providers: Vec::new(),
                });
            }
            records.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.source.cmp(&b.source)));

            CommandExecution {
                result: Ok(CommandOutput::DatesUnified(DatesUnifiedOutput {
                    source: "all".to_owned(),
                    zoom: Some(zoom),
                    all_dates: all_dates_set.into_iter().collect(),
                    records,
                    google_point: None,
                    google_aoi: Some(avail),
                    wayback_releases: Vec::new(),
                    wayback_dates: w_dates,
                    geojson_path,
                })),
                warnings: std::mem::take(warnings),
                metrics,
            }
        }
    }
}

fn filter_point_dates(
    point_res: &mut gehi_core::PointQueryResult,
    start_date: Option<PackedDate>,
    end_date: Option<PackedDate>,
) {
    if start_date.is_some() || end_date.is_some() {
        let mut filtered_all = BTreeSet::new();
        for zi in &mut point_res.per_zoom {
            zi.dated_tiles
                .retain(|r| date_in_range(r.packed_date, start_date, end_date));
            zi.dates = zi
                .dated_tiles
                .iter()
                .map(|r| r.packed_date.to_iso())
                .collect();
            for d in &zi.dates {
                filtered_all.insert(d.clone());
            }
        }
        point_res.all_dates = filtered_all.into_iter().collect();
    }
}

fn write_point_geojson(
    out_path: Option<&std::path::Path>,
    lon: f64,
    lat: f64,
    min_zoom: u8,
    max_zoom: u8,
    all_dates: &[String],
) -> gehi_core::Result<Option<std::path::PathBuf>> {
    let Some(path) = out_path else {
        return Ok(None);
    };
    let fc = serde_json::json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "geometry": {
                "type": "Point",
                "coordinates": [lon, lat]
            },
            "properties": {
                "min_zoom": min_zoom,
                "max_zoom": max_zoom,
                "date_count": all_dates.len(),
                "dates": all_dates
            }
        }]
    });
    write_json_atomic(path, &fc)?;
    Ok(Some(path.to_path_buf()))
}
