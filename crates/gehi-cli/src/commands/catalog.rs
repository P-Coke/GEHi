use crate::commands::CommandExecution;
use crate::commands::args::{CatalogArgs, CliSource, GlobalArgs};
use crate::commands::helpers::{
    build_engine_config, build_wayback_client, fail_early, parse_feature_specs, validate_fallback,
};
use crate::output::{CatalogOutput, CommandOutput};
use gehi_core::provider::{WAYBACK_MAX_ZOOM, WaybackClient};
use gehi_core::{
    CatalogEntry, CatalogFeatureSummary, CatalogOptions, CatalogReport, FeatureSpec, GehiEngine,
    GehiError, ImagerySource, MAX_LEVEL, PackedDate, Result,
};
use std::collections::HashMap;

pub async fn exec_catalog(
    global: &GlobalArgs,
    args: &CatalogArgs,
    warnings: &mut Vec<String>,
) -> CommandExecution {
    let features = match parse_feature_specs(&args.aoi) {
        Ok(f) => f,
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
    if matches!(args.source, CliSource::Wayback) && args.zoom > WAYBACK_MAX_ZOOM {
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
    if !args.min_coverage.is_finite() || !(0.0..=1.0).contains(&args.min_coverage) {
        return fail_early(
            GehiError::invalid_input(format!(
                "--min-coverage must be in [0.0, 1.0], got {}",
                args.min_coverage
            )),
            warnings,
        );
    }

    let date_from = match args.from.as_deref() {
        Some(s) => match PackedDate::parse_iso(s) {
            Ok(d) => Some(d),
            Err(e) => return fail_early(e, warnings),
        },
        None => None,
    };
    let date_to = match args.to.as_deref() {
        Some(s) => match PackedDate::parse_iso(s) {
            Ok(d) => Some(d),
            Err(e) => return fail_early(e, warnings),
        },
        None => None,
    };
    if let (Some(from), Some(to)) = (date_from, date_to)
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

    // Fast local budget check across features before touching the network.
    if args.max_tiles > 0 && !matches!(args.source, CliSource::Wayback) {
        let mut total_est: u64 = 0;
        for feat in &features {
            match feat.aoi.bbox_tile_count(args.zoom) {
                Ok(c) => total_est = total_est.saturating_add(c),
                Err(e) => return fail_early(e, warnings),
            }
            if total_est > args.max_tiles as u64 {
                return fail_early(
                    GehiError::budget_exceeded(format!(
                        "Catalog across {} features requires ~{total_est} tiles at zoom {}, exceeding --max-tiles guardrail ({})",
                        features.len(),
                        args.zoom,
                        args.max_tiles
                    ))
                    .with_hint("Lower -z/--zoom, split features, or raise --max-tiles (0 = unlimited)."),
                    warnings,
                );
            }
        }
    }

    let cfg = match build_engine_config(global, warnings, None, None) {
        Ok(c) => c,
        Err(e) => return fail_early(e, warnings),
    };

    let cat_opts = CatalogOptions {
        zoom: args.zoom,
        date_from,
        date_to,
        min_coverage: args.min_coverage,
        provider_include: (!args.provider_include.is_empty())
            .then(|| args.provider_include.clone()),
        provider_exclude: (!args.provider_exclude.is_empty())
            .then(|| args.provider_exclude.clone()),
        source: match args.source {
            CliSource::Wayback => ImagerySource::EsriWayback,
            CliSource::Google | CliSource::All => ImagerySource::GoogleEarth,
        },
        fallback_levels: args.fallback_levels,
        max_tiles: (args.max_tiles > 0).then_some(args.max_tiles),
        force_no_limit: args.max_tiles == 0,
    };

    let (report, metrics) = match args.source {
        CliSource::Google => {
            let engine = match GehiEngine::new(cfg) {
                Ok(e) => e,
                Err(e) => return fail_early(e, warnings),
            };
            let res = engine.query_catalog(&features, &cat_opts).await;
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());
            match res {
                Ok(rep) => (rep, metrics),
                Err(e) => {
                    return CommandExecution {
                        result: Err(e),
                        warnings: std::mem::take(warnings),
                        metrics,
                    };
                }
            }
        }
        CliSource::Wayback => {
            let client = match build_wayback_client(&cfg) {
                Ok(c) => c,
                Err(e) => return fail_early(e, warnings),
            };
            match query_wayback_catalog(&client, &features, &cat_opts).await {
                Ok(rep) => (rep, None),
                Err(e) => return fail_early(e, warnings),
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
            let mut wb_opts = cat_opts.clone();
            wb_opts.zoom = args.zoom.min(WAYBACK_MAX_ZOOM);
            wb_opts.source = ImagerySource::EsriWayback;

            let (g_res, w_res) = tokio::join!(
                engine.query_catalog(&features, &cat_opts),
                query_wayback_catalog(&client, &features, &wb_opts)
            );
            let _ = engine.flush().await;
            let metrics = Some(engine.metrics());

            let g_rep = match g_res {
                Ok(r) => r,
                Err(e) => {
                    return CommandExecution {
                        result: Err(e),
                        warnings: std::mem::take(warnings),
                        metrics,
                    };
                }
            };
            let w_rep = match w_res {
                Ok(r) => Some(r),
                Err(e) => {
                    warnings.push(format!("Esri Wayback catalog failed: {}", e.message));
                    None
                }
            };
            (merge_catalog_reports(g_rep, w_rep), metrics)
        }
    };

    let csv_path = match args.out_csv.as_deref() {
        Some(p) => match report.write_catalog_csv(p) {
            Ok(written) => Some(written),
            Err(e) => {
                return CommandExecution {
                    result: Err(e),
                    warnings: std::mem::take(warnings),
                    metrics,
                };
            }
        },
        None => None,
    };

    let matrix_path = match args.out_matrix.as_deref() {
        Some(p) => match report.write_coverage_matrix_csv(p) {
            Ok(written) => Some(written),
            Err(e) => {
                return CommandExecution {
                    result: Err(e),
                    warnings: std::mem::take(warnings),
                    metrics,
                };
            }
        },
        None => None,
    };

    let out = CatalogOutput {
        source: args.source.as_str().to_owned(),
        zoom: report.zoom,
        features_count: report.feature_count,
        records_count: report.entries.len(),
        total_tiles_unique: report.total_tiles_unique,
        qp_requests_http: report.qp_requests_http,
        qp_cache_hits: report.qp_cache_hits,
        csv_path,
        matrix_path,
        features: report.features,
        records: report.entries,
    };

    CommandExecution {
        result: Ok(CommandOutput::Catalog(out)),
        warnings: std::mem::take(warnings),
        metrics,
    }
}

pub async fn query_wayback_catalog(
    client: &WaybackClient,
    features: &[FeatureSpec],
    opts: &CatalogOptions,
) -> Result<CatalogReport> {
    let mut feature_summaries = Vec::with_capacity(features.len());
    let mut entries = Vec::new();
    let mut total_tiles_unique = 0usize;

    for feat in features {
        let covs = client
            .query_aoi_availability(&feat.aoi, opts.zoom, opts.date_from, opts.date_to)
            .await?;

        let mut dates_available = 0usize;
        let mut best_cov = 0.0f64;
        let mut sampled = 0usize;

        for c in covs {
            sampled = sampled.max(c.sampled_tiles);
            if c.coverage_ratio < opts.min_coverage {
                continue;
            }
            if !wayback_provider_allowed(
                c.release_num,
                &c.item_title,
                opts.provider_include.as_deref(),
                opts.provider_exclude.as_deref(),
            ) {
                continue;
            }
            dates_available += 1;
            best_cov = best_cov.max(c.coverage_ratio);
            entries.push(CatalogEntry {
                feature_id: feat.id.clone(),
                source: ImagerySource::EsriWayback,
                date: c.release_date.to_iso(),
                packed_date: c.release_date,
                year: c.release_date.year() as u16,
                month: c.release_date.month() as u8,
                provider_id: c.release_num,
                provider_name: c.item_title,
                coverage_ratio: c.coverage_ratio,
                exact_tiles: c.changed_tiles,
                total_tiles: c.sampled_tiles,
                zoom: opts.zoom,
                select: false,
            });
        }

        total_tiles_unique += sampled;
        feature_summaries.push(CatalogFeatureSummary {
            feature_id: feat.id.clone(),
            total_tiles: sampled,
            dates_available,
            best_coverage_ratio: best_cov,
        });
    }

    Ok(CatalogReport {
        source: ImagerySource::EsriWayback,
        zoom: opts.zoom,
        feature_count: features.len(),
        total_tiles_unique,
        qp_requests_http: 0,
        qp_cache_hits: 0,
        features: feature_summaries,
        entries,
    })
}

fn wayback_provider_allowed(
    release_num: u32,
    title: &str,
    include: Option<&[String]>,
    exclude: Option<&[String]>,
) -> bool {
    let title_lc = title.to_ascii_lowercase();
    let num_s = release_num.to_string();
    let matches_any = |pats: &[String]| {
        pats.iter().any(|p| {
            let plc = p.to_ascii_lowercase();
            title_lc.contains(&plc) || num_s.contains(&plc)
        })
    };
    if let Some(inc) = include
        && !inc.is_empty()
        && !matches_any(inc)
    {
        return false;
    }
    if let Some(exc) = exclude
        && !exc.is_empty()
        && matches_any(exc)
    {
        return false;
    }
    true
}

fn merge_catalog_reports(
    mut google: CatalogReport,
    wayback: Option<CatalogReport>,
) -> CatalogReport {
    let Some(wb) = wayback else {
        return google;
    };
    google.entries.extend(wb.entries);
    google.entries.sort_by(|a, b| {
        a.feature_id
            .cmp(&b.feature_id)
            .then_with(|| a.packed_date.cmp(&b.packed_date))
            .then_with(|| a.source.as_str().cmp(b.source.as_str()))
    });

    let mut wb_by_id: HashMap<String, CatalogFeatureSummary> = wb
        .features
        .into_iter()
        .map(|f| (f.feature_id.clone(), f))
        .collect();
    for feat in &mut google.features {
        if let Some(wf) = wb_by_id.remove(&feat.feature_id) {
            feat.dates_available += wf.dates_available;
            feat.best_coverage_ratio = feat.best_coverage_ratio.max(wf.best_coverage_ratio);
        }
    }
    google
}
