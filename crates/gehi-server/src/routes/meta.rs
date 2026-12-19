use crate::priority::isotropic_deg_d2;
use crate::routes::tiles::{TileRenderRequest, resolve_or_render_tile};
use crate::routes::{ApiError, ParsedDateSpec, parse_policy_opt, split_csv_opt};
use crate::state::{ServerState, TileSource};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gehi_core::engine::interactive::compute_effective_source_zoom;
use gehi_core::provider::{
    WAYBACK_MAX_ZOOM, WEB_MERCATOR_MAX_LAT, WaybackTileQuery, aoi_to_xyz_tiles,
};
use gehi_core::{
    Aoi, AvailabilityOptions, BBox, DateMatchPolicy, GehiError, ImagerySource, KeyholeTile,
    MAX_LEVEL, PackedDate, XyzOutputFormat, XyzRenderOptions,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub struct ViewportUpdateRequest {
    pub center_lon: f64,
    pub center_lat: f64,
    pub zoom: u8,
    #[serde(rename = "gen")]
    pub generation: Option<u64>,
}

/// `POST /api/viewport` — lock-free update of the active client viewport center & generation
/// used by the Center-First `PriorityGate` on L1 cache misses.
pub async fn post_viewport(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<ViewportUpdateRequest>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    if !req.center_lon.is_finite()
        || !req.center_lat.is_finite()
        || req.center_lon.abs() > 180.0
        || req.center_lat.abs() > 90.0
    {
        return Err(ApiError(GehiError::invalid_input(format!(
            "Invalid viewport center coordinates: lon={}, lat={}",
            req.center_lon, req.center_lat
        ))));
    }
    if req.zoom > MAX_LEVEL {
        return Err(ApiError(GehiError::invalid_input(format!(
            "Viewport zoom {} exceeds MAX_LEVEL ({MAX_LEVEL})",
            req.zoom
        ))));
    }

    let hint = state
        .viewport
        .update(req.center_lon, req.center_lat, req.zoom, req.generation);
    // Cancel any background prefetch targeting the previous viewport so panning/zooming
    // never fights stale background warm-up for bandwidth or concurrency slots.
    state.cancel_active_prefetch();
    Ok(Json(serde_json::json!({
        "ok": true,
        "viewport": hint,
    })))
}

#[derive(Debug, Deserialize)]
pub struct DatesQueryParams {
    pub bbox: String,
    pub z: u8,
    pub source: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub fallback: Option<u8>,
    pub min_coverage: Option<f64>,
    pub include_geojson: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnifiedTimelineEntry {
    pub date: String,
    pub source: String,
    pub coverage_ratio: f64,
    pub tile_count: Option<usize>,
    pub providers: Vec<u32>,
    pub release_num: Option<u32>,
    pub item_title: Option<String>,
}

/// `GET /api/dates?bbox=W,S,E,N&z=17&source=google|wayback|all`
pub async fn get_dates(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<DatesQueryParams>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let bbox = BBox::parse_str(&q.bbox)?;
    let aoi = Aoi::from_bbox(bbox);
    let date_from = q
        .from
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PackedDate::parse_iso)
        .transpose()?;
    let date_to =
        q.to.as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(PackedDate::parse_iso)
            .transpose()?;
    let fallback_levels = q.fallback.unwrap_or(0).min(8);
    let min_coverage = q.min_coverage.unwrap_or(0.0);
    let include_geojson = q.include_geojson.unwrap_or(false);

    let source_str = q
        .source
        .as_deref()
        .unwrap_or("google")
        .trim()
        .to_ascii_lowercase();
    let parsed_source = ImagerySource::parse_str(&source_str)?;
    let want_google = matches!(
        parsed_source,
        ImagerySource::GoogleEarth | ImagerySource::All
    );
    let want_wayback = matches!(
        parsed_source,
        ImagerySource::EsriWayback | ImagerySource::All
    );

    let runtime = state.runtime();
    let g_opts = AvailabilityOptions {
        start_date: date_from,
        end_date: date_to,
        include_geojson,
        fallback_levels,
    };

    let (google_res, wayback_res) = tokio::join!(
        async {
            if want_google {
                Some(
                    runtime
                        .engine
                        .query_availability_with_limit(&aoi, q.z, &g_opts, Some(1024), false)
                        .await,
                )
            } else {
                None
            }
        },
        async {
            if want_wayback {
                let wz = q.z.min(WAYBACK_MAX_ZOOM);
                Some(
                    runtime
                        .wayback
                        .query_aoi_availability(&aoi, wz, date_from, date_to)
                        .await,
                )
            } else {
                None
            }
        }
    );

    let mut warnings: Vec<String> = Vec::new();
    let mut google_err: Option<GehiError> = None;
    let google_val = match google_res {
        Some(Ok(mut avail)) => {
            runtime.dbroot_ready.store(true, Ordering::Relaxed);
            if min_coverage > 0.0 {
                avail.dates.retain(|d| d.coverage_ratio >= min_coverage);
            }
            Some(avail)
        }
        Some(Err(err)) => {
            if parsed_source == ImagerySource::All {
                warnings.push(format!("google: {err}"));
                google_err = Some(err);
                None
            } else {
                return Err(ApiError(err));
            }
        }
        None => None,
    };

    let mut wayback_err: Option<GehiError> = None;
    let wayback_val = match wayback_res {
        Some(Ok(avail)) => {
            runtime.wayback_ready.store(true, Ordering::Relaxed);
            Some(avail)
        }
        Some(Err(err)) => {
            if parsed_source == ImagerySource::All {
                warnings.push(format!("wayback: {err}"));
                wayback_err = Some(err);
                None
            } else {
                return Err(ApiError(err));
            }
        }
        None => None,
    };

    if parsed_source == ImagerySource::All
        && google_val.is_none()
        && wayback_val.is_none()
        && let Some(err) = google_err.or(wayback_err)
    {
        return Err(ApiError(err));
    }

    let mut timeline: Vec<UnifiedTimelineEntry> = Vec::new();
    if let Some(ref g) = google_val {
        for d in &g.dates {
            timeline.push(UnifiedTimelineEntry {
                date: d.date.clone(),
                source: "google".to_owned(),
                coverage_ratio: d.coverage_ratio,
                tile_count: Some(d.tile_count),
                providers: d.providers.clone(),
                release_num: None,
                item_title: None,
            });
        }
    }
    if let Some(ref wb) = wayback_val {
        for d in wb {
            timeline.push(UnifiedTimelineEntry {
                date: d.release_date.to_iso(),
                source: "wayback".to_owned(),
                coverage_ratio: d.coverage_ratio,
                tile_count: Some(d.changed_tiles),
                providers: Vec::new(),
                release_num: Some(d.release_num),
                item_title: Some(d.item_title.clone()),
            });
        }
    }
    timeline.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.source.cmp(&b.source)));

    Ok(Json(serde_json::json!({
        "ok": true,
        "source": source_str,
        "zoom": q.z,
        "bounds": bbox,
        "timeline": timeline,
        "google": google_val,
        "wayback": wayback_val,
        "warnings": warnings,
    })))
}

const WEBMERCATOR_RES_Z0_256: f64 = 156_543.033_928_040_97;

fn gsd_meters_at_lat(lat_deg: f64, zoom: u8) -> f64 {
    let clamped_lat = lat_deg.clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let cos_lat = clamped_lat.to_radians().cos().abs().max(1e-6);
    WEBMERCATOR_RES_Z0_256 * cos_lat / (1u64 << zoom) as f64
}

#[derive(Debug, Deserialize)]
pub struct PointDatesQueryParams {
    pub lon: f64,
    pub lat: f64,
    pub source: Option<String>,
    pub min_zoom: Option<u8>,
    pub max_zoom: Option<u8>,
    pub fallback: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PointDateRecordJson {
    pub date: String,
    pub source: String,
    pub epoch: Option<u32>,
    pub provider_id: Option<u32>,
    pub copyright: Option<String>,
    pub release_num: Option<u32>,
    pub tile_id: Option<String>,
    pub tile_bounds: Option<BBox>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PointZoomSummaryJson {
    pub zoom: u8,
    pub gsd_m: f64,
    pub tile_id: String,
    pub got_tile_id: Option<String>,
    pub is_fallback: bool,
    pub tile_bounds: BBox,
    pub date_count: usize,
    pub dates: Vec<String>,
    pub dated_tiles: Vec<PointDateRecordJson>,
}

/// `GET /api/point-dates?lon=...&lat=...&source=google|wayback|all&min_zoom=10&max_zoom=20&fallback=0`
///
/// Queries historical imagery distribution across a range of zoom levels for a single geographic
/// point using one deduplicated `qp-*` BFS pass (Google) and/or concurrent `tilemap` probes
/// (Wayback), issuing zero imagery tile HTTP requests.
pub async fn get_point_dates(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<PointDatesQueryParams>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    if !q.lon.is_finite() || !q.lat.is_finite() || q.lon.abs() > 180.0 || q.lat.abs() > 90.0 {
        return Err(ApiError(GehiError::invalid_input(format!(
            "Invalid point coordinates: lon={}, lat={}",
            q.lon, q.lat
        ))));
    }

    let raw_src = q
        .source
        .as_deref()
        .unwrap_or("google")
        .trim()
        .to_ascii_lowercase();
    let is_all = matches!(raw_src.as_str(), "all" | "both");
    let single_source = if is_all {
        None
    } else {
        Some(TileSource::parse_str(&raw_src)?)
    };

    let want_google = is_all
        || matches!(
            single_source,
            Some(TileSource::Google | TileSource::GoogleDefault)
        );
    let want_wayback = is_all || matches!(single_source, Some(TileSource::Wayback));

    let min_zoom = q.min_zoom.unwrap_or(10).min(MAX_LEVEL);
    let max_cap = if !want_google && want_wayback {
        WAYBACK_MAX_ZOOM
    } else {
        MAX_LEVEL
    };
    let max_zoom = q.max_zoom.unwrap_or(20).min(max_cap);
    if min_zoom > max_zoom {
        return Err(ApiError(GehiError::invalid_input(format!(
            "min_zoom ({min_zoom}) cannot exceed max_zoom ({max_zoom})"
        ))));
    }
    let fallback_levels = q.fallback.unwrap_or(0).min(8);

    let runtime = state.runtime();
    let (google_res, wayback_res) = tokio::join!(
        async {
            if !want_google {
                return None;
            }
            Some(
                runtime
                    .engine
                    .query_point(q.lon, q.lat, min_zoom, max_zoom, fallback_levels)
                    .await,
            )
        },
        async {
            if !want_wayback {
                return None;
            }
            let wb_max = max_zoom.min(WAYBACK_MAX_ZOOM);
            if min_zoom > wb_max {
                return Some(Ok(Vec::new()));
            }
            Some(
                runtime
                    .wayback
                    .query_multi_zoom_changes(q.lon, q.lat, min_zoom, wb_max)
                    .await,
            )
        }
    );

    let mut warnings: Vec<String> = Vec::new();
    let mut google_err: Option<GehiError> = None;
    let google_ok = match google_res {
        Some(Ok(res)) => {
            runtime.dbroot_ready.store(true, Ordering::Relaxed);
            Some(res)
        }
        Some(Err(err)) => {
            if is_all {
                warnings.push(format!("google: {err}"));
                google_err = Some(err);
                None
            } else {
                return Err(ApiError(err));
            }
        }
        None => None,
    };

    let mut wayback_err: Option<GehiError> = None;
    let wayback_ok = match wayback_res {
        Some(Ok(rows)) => {
            runtime.wayback_ready.store(true, Ordering::Relaxed);
            Some(rows)
        }
        Some(Err(err)) => {
            if is_all {
                warnings.push(format!("wayback: {err}"));
                wayback_err = Some(err);
                None
            } else {
                return Err(ApiError(err));
            }
        }
        None => None,
    };

    if is_all
        && google_ok.is_none()
        && wayback_ok.is_none()
        && let Some(err) = google_err.or(wayback_err)
    {
        return Err(ApiError(err));
    }

    let mut google_by_zoom: HashMap<u8, PointZoomSummaryJson> = HashMap::new();
    let mut qp_requests_http = 0u64;
    let mut qp_cache_hits = 0u64;
    if let Some(res) = google_ok {
        qp_requests_http = res.qp_requests_http;
        qp_cache_hits = res.qp_cache_hits;
        for item in res.per_zoom {
            let bounds_tile = item
                .got_tile_path
                .as_deref()
                .and_then(|p| KeyholeTile::from_path(p).ok())
                .or_else(|| KeyholeTile::from_path(&item.tile_path).ok())
                .map(|t| t.bounds())
                .unwrap_or(BBox {
                    west: q.lon,
                    south: q.lat,
                    east: q.lon,
                    north: q.lat,
                });
            let rec_tile_id = item
                .got_tile_path
                .clone()
                .unwrap_or_else(|| item.tile_path.clone());
            let mut dated_tiles = Vec::with_capacity(item.dated_tiles.len());
            for rec in &item.dated_tiles {
                let copyright = if rec.provider != 0 {
                    runtime.engine.provider_copyright(rec.provider)
                } else {
                    None
                };
                dated_tiles.push(PointDateRecordJson {
                    date: rec.packed_date.to_iso(),
                    source: "google".to_owned(),
                    epoch: Some(rec.epoch),
                    provider_id: (rec.provider != 0).then_some(rec.provider),
                    copyright,
                    release_num: None,
                    tile_id: Some(rec_tile_id.clone()),
                    tile_bounds: Some(bounds_tile),
                });
            }
            google_by_zoom.insert(
                item.zoom,
                PointZoomSummaryJson {
                    zoom: item.zoom,
                    gsd_m: gsd_meters_at_lat(q.lat, item.zoom),
                    tile_id: item.tile_path,
                    got_tile_id: item.got_tile_path,
                    is_fallback: item.is_fallback,
                    tile_bounds: bounds_tile,
                    date_count: item.dates.len(),
                    dates: item.dates,
                    dated_tiles,
                },
            );
        }
    }

    let mut wayback_by_zoom: HashMap<u8, PointZoomSummaryJson> = HashMap::new();
    if let Some(zoom_results) = wayback_ok {
        for (z, tile, mut releases) in zoom_results {
            releases.sort_by(|a, b| {
                a.release_date
                    .cmp(&b.release_date)
                    .then_with(|| a.release_num.cmp(&b.release_num))
            });
            let bounds = tile.wgs84_bounds();
            let tile_id = format!("{}/{}/{}", tile.z, tile.x, tile.y);
            let mut dates = Vec::with_capacity(releases.len());
            let mut dated_tiles = Vec::with_capacity(releases.len());
            for rel in &releases {
                let iso = rel.release_date.to_iso();
                dates.push(iso.clone());
                dated_tiles.push(PointDateRecordJson {
                    date: iso,
                    source: "wayback".to_owned(),
                    epoch: None,
                    provider_id: None,
                    copyright: Some(rel.item_title.clone()),
                    release_num: Some(rel.release_num),
                    tile_id: Some(tile_id.clone()),
                    tile_bounds: Some(bounds),
                });
            }
            let has_data = !dated_tiles.is_empty();
            wayback_by_zoom.insert(
                z,
                PointZoomSummaryJson {
                    zoom: z,
                    gsd_m: gsd_meters_at_lat(q.lat, z),
                    tile_id: tile_id.clone(),
                    got_tile_id: has_data.then_some(tile_id),
                    is_fallback: false,
                    tile_bounds: bounds,
                    date_count: dates.len(),
                    dates,
                    dated_tiles,
                },
            );
        }
    }

    let mut all_dates: BTreeSet<String> = BTreeSet::new();
    let mut per_zoom: Vec<PointZoomSummaryJson> =
        Vec::with_capacity((max_zoom - min_zoom + 1) as usize);

    for z in min_zoom..=max_zoom {
        match (google_by_zoom.remove(&z), wayback_by_zoom.remove(&z)) {
            (Some(g), None) => {
                for d in &g.dates {
                    all_dates.insert(d.clone());
                }
                per_zoom.push(g);
            }
            (None, Some(w)) => {
                for d in &w.dates {
                    all_dates.insert(d.clone());
                }
                per_zoom.push(w);
            }
            (Some(g), Some(w)) => {
                let mut merged_records =
                    Vec::with_capacity(g.dated_tiles.len() + w.dated_tiles.len());
                merged_records.extend(g.dated_tiles);
                merged_records.extend(w.dated_tiles);
                merged_records.sort_by(|a, b| {
                    a.date
                        .cmp(&b.date)
                        .then_with(|| a.source.cmp(&b.source))
                        .then_with(|| a.release_num.cmp(&b.release_num))
                });
                let mut zoom_dates_set: BTreeSet<String> = BTreeSet::new();
                for rec in &merged_records {
                    zoom_dates_set.insert(rec.date.clone());
                    all_dates.insert(rec.date.clone());
                }
                let g_native = g.date_count > 0 && !g.is_fallback;
                let w_native = w.date_count > 0 && !w.is_fallback;
                let prefer_google = g_native || !w_native;
                let (tile_id, got_tile_id, tile_bounds) = if prefer_google {
                    (g.tile_id, g.got_tile_id.or(w.got_tile_id), g.tile_bounds)
                } else {
                    (w.tile_id, w.got_tile_id.or(g.got_tile_id), w.tile_bounds)
                };
                let is_fallback = !(g_native || w_native) && (g.is_fallback || w.is_fallback);
                let dates_vec: Vec<String> = zoom_dates_set.into_iter().collect();
                per_zoom.push(PointZoomSummaryJson {
                    zoom: z,
                    gsd_m: gsd_meters_at_lat(q.lat, z),
                    tile_id,
                    got_tile_id,
                    is_fallback,
                    tile_bounds,
                    date_count: merged_records.len(),
                    dates: dates_vec,
                    dated_tiles: merged_records,
                });
            }
            (None, None) => {}
        }
    }

    let out_source = if is_all {
        "all"
    } else {
        single_source.map(|s| s.as_str()).unwrap_or("google")
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "source": out_source,
        "lon": q.lon,
        "lat": q.lat,
        "min_zoom": min_zoom,
        "max_zoom": max_zoom,
        "all_dates": all_dates.into_iter().collect::<Vec<_>>(),
        "per_zoom": per_zoom,
        "qp_requests_http": qp_requests_http,
        "qp_cache_hits": qp_cache_hits,
        "warnings": warnings,
    })))
}

#[derive(Debug, Deserialize)]
pub struct IdentifyQueryParams {
    pub lon: f64,
    pub lat: f64,
    pub z: u8,
    pub source: Option<String>,
    pub date: Option<String>,
    pub policy: Option<String>,
    pub fallback: Option<u8>,
    pub max_diff: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: Option<i8>,
    pub default_fallback: Option<bool>,
    pub provider_inc: Option<String>,
    pub provider_exc: Option<String>,
}

/// `GET /api/identify?lon=...&lat=...&z=18&source=google&date=2024-12-07`
pub async fn get_identify(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<IdentifyQueryParams>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let source = TileSource::parse_str(q.source.as_deref().unwrap_or("google"))?;
    let date_spec = ParsedDateSpec::parse_str(q.date.as_deref().unwrap_or("latest"))?;
    let policy = parse_policy_opt(q.policy.as_deref())?;
    let fallback_levels = q.fallback.unwrap_or(6).min(8);
    let zoom_offset = q.zoom_offset.unwrap_or(0).clamp(-4, 2);
    let allow_default_layer_fallback = q
        .default_fallback
        .unwrap_or(policy != DateMatchPolicy::Exact);

    let runtime = state.runtime();
    let report = match source {
        TileSource::Wayback => {
            let eff_z = q.lock_zoom.unwrap_or(q.z).min(WAYBACK_MAX_ZOOM);
            let wb_query = WaybackTileQuery {
                release_num: date_spec.as_release_num(),
                target_date: date_spec.as_date(),
                match_policy: policy,
                max_date_diff_days: q.max_diff,
            };
            runtime
                .wayback
                .identify_point_with_query(q.lon, q.lat, eff_z, &wb_query)
                .await?
        }
        TileSource::Google | TileSource::GoogleDefault => {
            let opts = XyzRenderOptions {
                target_date: date_spec.as_date(),
                match_policy: policy,
                fallback_levels,
                max_date_diff_days: q.max_diff,
                source_zoom_override: q.lock_zoom,
                zoom_offset,
                allow_default_layer_fallback,
                default_layer_only: matches!(source, TileSource::GoogleDefault),
                provider_include: split_csv_opt(q.provider_inc.as_deref()),
                provider_exclude: split_csv_opt(q.provider_exc.as_deref()),
                output_format: XyzOutputFormat::Auto,
                jpeg_quality: state.default_jpeg_quality,
                tile_size: 256,
            };
            runtime
                .engine
                .identify_point_tile(q.lon, q.lat, q.z, &opts)
                .await?
        }
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "identify": report,
    })))
}

#[derive(Debug, Deserialize)]
pub struct FilmstripTileParams {
    pub lon: f64,
    pub lat: f64,
    pub z: u8,
    pub source: Option<String>,
    pub date: Option<String>,
    pub policy: Option<String>,
    pub fallback: Option<u8>,
    pub max_diff: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: Option<i8>,
    pub size: Option<u32>,
    pub ext: Option<String>,
    pub quality: Option<u8>,
}

/// `GET /api/filmstrip/tile?lon=...&lat=...&z=18&source=google&date=2022-05-01&size=256`
pub async fn get_filmstrip_tile(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<FilmstripTileParams>,
) -> std::result::Result<Response, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let source = TileSource::parse_str(q.source.as_deref().unwrap_or("google"))?;
    let date_spec = ParsedDateSpec::parse_str(q.date.as_deref().unwrap_or("latest"))?;
    let policy = parse_policy_opt(q.policy.as_deref())?;
    let fallback_levels = q.fallback.unwrap_or(4).min(8);
    let size = q.size.unwrap_or(256).clamp(64, 512);
    let format = match q.ext.as_deref() {
        Some(e) if !e.trim().is_empty() => XyzOutputFormat::parse_str(e)?,
        _ => XyzOutputFormat::Auto,
    };
    let quality = q
        .quality
        .unwrap_or(state.default_jpeg_quality)
        .clamp(40, 100);

    let runtime = state.runtime();
    let encoded = match source {
        TileSource::Wayback => {
            let eff_z = q.lock_zoom.unwrap_or(q.z).min(WAYBACK_MAX_ZOOM);
            let wb_query = WaybackTileQuery {
                release_num: date_spec.as_release_num(),
                target_date: date_spec.as_date(),
                match_policy: policy,
                max_date_diff_days: q.max_diff,
            };
            runtime
                .wayback
                .render_point_patch_with_query(
                    (q.lon, q.lat),
                    eff_z,
                    size,
                    &wb_query,
                    format,
                    quality,
                )
                .await?
        }
        TileSource::Google | TileSource::GoogleDefault => {
            let opts = XyzRenderOptions {
                target_date: date_spec.as_date(),
                match_policy: policy,
                fallback_levels,
                max_date_diff_days: q.max_diff,
                source_zoom_override: q.lock_zoom,
                zoom_offset: q.zoom_offset.unwrap_or(0).clamp(-4, 2),
                allow_default_layer_fallback: policy != DateMatchPolicy::Exact,
                default_layer_only: matches!(source, TileSource::GoogleDefault),
                provider_include: Vec::new(),
                provider_exclude: Vec::new(),
                output_format: format,
                jpeg_quality: quality,
                tile_size: 256,
            };
            runtime
                .engine
                .render_point_patch(q.lon, q.lat, q.z, size, &opts)
                .await?
        }
    };

    let mut resp = (StatusCode::OK, encoded.bytes).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(encoded.content_type),
    );
    let cache_control = if date_spec.is_immutable() {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=300"
    };
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    let dates_joined = encoded.actual_dates.join(",");
    if !dates_joined.is_empty()
        && let Ok(hv) = HeaderValue::from_str(&dates_joined)
    {
        headers.insert(header::HeaderName::from_static("x-gehi-actual-dates"), hv);
    }

    Ok(resp)
}

#[derive(Debug, Deserialize)]
pub struct QaGridQueryParams {
    pub bbox: String,
    pub z: u8,
    pub source: Option<String>,
    pub date: Option<String>,
    pub policy: Option<String>,
    pub fallback: Option<u8>,
    pub max_diff: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: Option<i8>,
    pub default_fallback: Option<bool>,
    pub provider_inc: Option<String>,
    pub provider_exc: Option<String>,
    pub max_tiles: Option<usize>,
}

/// `GET /api/qa-grid?bbox=W,S,E,N&z=17&source=google&date=2024-12-07`
pub async fn get_qa_grid(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<QaGridQueryParams>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let bbox = BBox::parse_str(&q.bbox)?;
    let aoi = Aoi::from_bbox(bbox);
    let source = TileSource::parse_str(q.source.as_deref().unwrap_or("google"))?;
    let date_spec = ParsedDateSpec::parse_str(q.date.as_deref().unwrap_or("latest"))?;
    let policy = parse_policy_opt(q.policy.as_deref())?;
    let fallback_levels = q.fallback.unwrap_or(6).min(8);

    let runtime = state.runtime();
    let grid = match source {
        TileSource::Wayback => {
            let eff_z = q.lock_zoom.unwrap_or(q.z).min(WAYBACK_MAX_ZOOM);
            let wb_query = WaybackTileQuery {
                release_num: date_spec.as_release_num(),
                target_date: date_spec.as_date(),
                match_policy: policy,
                max_date_diff_days: q.max_diff,
            };
            runtime
                .wayback
                .inspect_viewport_with_query(&aoi, eff_z, &wb_query, q.max_tiles)
                .await?
        }
        TileSource::Google | TileSource::GoogleDefault => {
            let opts = XyzRenderOptions {
                target_date: date_spec.as_date(),
                match_policy: policy,
                fallback_levels,
                max_date_diff_days: q.max_diff,
                source_zoom_override: q.lock_zoom,
                zoom_offset: q.zoom_offset.unwrap_or(0).clamp(-4, 2),
                allow_default_layer_fallback: q
                    .default_fallback
                    .unwrap_or(policy != DateMatchPolicy::Exact),
                default_layer_only: matches!(source, TileSource::GoogleDefault),
                provider_include: split_csv_opt(q.provider_inc.as_deref()),
                provider_exclude: split_csv_opt(q.provider_exc.as_deref()),
                output_format: XyzOutputFormat::Auto,
                jpeg_quality: state.default_jpeg_quality,
                tile_size: 256,
            };
            runtime
                .engine
                .inspect_viewport_tiles(&aoi, q.z, &opts, q.max_tiles)
                .await?
        }
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "qa_grid": grid,
    })))
}

#[derive(Debug, Deserialize)]
pub struct PrefetchRequest {
    pub bbox: String,
    pub z: u8,
    pub source: Option<String>,
    pub dates: Vec<String>,
    pub policy: Option<String>,
    pub fallback: Option<u8>,
    pub max_diff: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: Option<i8>,
    pub format: Option<String>,
    pub max_tiles: Option<usize>,
    pub tile_size: Option<u32>,
    /// Optional viewport generation counter; prefetch aborts immediately if a newer viewport
    /// generation is reported via `POST /api/viewport`.
    #[serde(rename = "gen")]
    pub generation: Option<u64>,
    /// When `true`, also warms surrounding neighbor-ring `qp-*` quadtree packets (zero extra
    /// imagery fetches) so panning sideways hits hot metadata immediately.
    #[serde(default)]
    pub prefetch_neighbor_packets: bool,
}

/// `POST /api/prefetch` — concurrency amplifier (`6 -> 64+` upstream streams):
/// 1. Orders viewport XYZ tiles in a center-outward spiral from the bbox center.
/// 2. For Google sources, executes ONE joint 4-level `qp-*` BFS pass over the viewport (and
///    optional neighbor ring) before fanning out tile renders, eliminating serial packet RTTs.
/// 3. Warms tiles into L1 cache concurrently while yielding whenever live viewport pressure exists.
pub async fn post_prefetch(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<PrefetchRequest>,
) -> std::result::Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let bbox = BBox::parse_str(&req.bbox)?;
    let aoi = Aoi::from_bbox(bbox);
    let source = TileSource::parse_str(req.source.as_deref().unwrap_or("google"))?;
    let policy = parse_policy_opt(req.policy.as_deref())?;
    let fallback_levels = req.fallback.unwrap_or(6).min(8);
    let zoom_offset = req.zoom_offset.unwrap_or(0).clamp(-4, 2);
    let format = match req.format.as_deref() {
        Some(f) if !f.trim().is_empty() => XyzOutputFormat::parse_str(f)?,
        _ => XyzOutputFormat::Auto,
    };
    let tile_size = req.tile_size.unwrap_or(256);
    if tile_size != 256 && tile_size != 512 {
        return Err(ApiError(GehiError::invalid_input(format!(
            "Unsupported tile_size {tile_size}; expected 256 or 512"
        ))));
    }

    let mut parsed_dates = Vec::with_capacity(req.dates.len());
    for d in &req.dates {
        parsed_dates.push(ParsedDateSpec::parse_str(d)?);
    }

    let xyz_z = req.z.min(WAYBACK_MAX_ZOOM);
    let mut xyz_tiles = aoi_to_xyz_tiles(&aoi, xyz_z)?;

    // Sort XYZ tiles from bbox center outward (center-first spiral order).
    let cx_lon = 0.5 * (bbox.west + bbox.east);
    let cy_lat = 0.5 * (bbox.south + bbox.north);
    xyz_tiles.sort_by(|a, b| {
        let ba = a.wgs84_bounds();
        let bb = b.wgs84_bounds();
        let da = isotropic_deg_d2(
            0.5 * (ba.west + ba.east),
            0.5 * (ba.south + ba.north),
            cx_lon,
            cy_lat,
        );
        let db = isotropic_deg_d2(
            0.5 * (bb.west + bb.east),
            0.5 * (bb.south + bb.north),
            cx_lon,
            cy_lat,
        );
        da.total_cmp(&db)
    });

    let cap = req.max_tiles.unwrap_or(96).min(160);
    let mut work: Vec<(ParsedDateSpec, u8, u32, u32)> = Vec::new();
    'outer: for ds in parsed_dates {
        for tile in &xyz_tiles {
            if work.len() >= cap {
                break 'outer;
            }
            work.push((ds.clone(), tile.z, tile.x, tile.y));
        }
    }
    let scheduled = work.len();
    let is_google = matches!(source, TileSource::Google | TileSource::GoogleDefault);
    let neighbor_packets = req.prefetch_neighbor_packets && is_google;
    let joint_bfs_scheduled = is_google && (scheduled > 0 || neighbor_packets);

    if scheduled == 0 && !neighbor_packets {
        return Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "ok": true,
                "scheduled_tiles": 0,
                "joint_bfs_scheduled": false,
                "neighbor_packets": false,
                "tile_size": tile_size,
            })),
        ));
    }

    let quality = state.default_jpeg_quality;
    let runtime = state.runtime();
    let state_bg = Arc::clone(&state);
    let (cancel_flag, current_vp_gen) = state.begin_prefetch_generation();
    let expected_vp_gen = req.generation.or(current_vp_gen);
    let base_z = if tile_size == 512 {
        xyz_z.saturating_add(1).min(MAX_LEVEL)
    } else {
        xyz_z
    };
    let bfs_zoom = compute_effective_source_zoom(base_z, req.lock_zoom, zoom_offset, true);
    let bfs_aoi = if neighbor_packets {
        expand_bbox_ring(bbox, 0.5)
            .map(Aoi::from_bbox)
            .unwrap_or_else(|_| aoi.clone())
    } else {
        aoi
    };

    tokio::spawn(async move {
        let is_stale = |st: &ServerState, flag: &std::sync::atomic::AtomicBool| -> bool {
            if flag.load(Ordering::Relaxed) {
                return true;
            }
            if let Some(exp_gen) = expected_vp_gen
                && st.viewport.get().is_some_and(|v| v.generation > exp_gen)
            {
                return true;
            }
            false
        };

        if is_stale(&state_bg, &cancel_flag) {
            return;
        }

        // Step 1: Single joint 4-level qp-* BFS across the entire viewport (+ optional neighbor ring)
        // so all subsequent tile renders hit parsed_packets L1 with zero serial packet RTTs.
        if joint_bfs_scheduled {
            let _ = runtime
                .engine
                .warm_packets_for_aoi(&bfs_aoi, bfs_zoom, fallback_levels, Some(1024))
                .await;
        }

        // Step 2: High-concurrency spiral tile warming into rendered L1 + decoded L1 cache.
        for (ds, z, x, y) in work {
            if is_stale(&state_bg, &cancel_flag) {
                break;
            }
            // Yield gently when live viewport tile requests have active pressure.
            if state_bg.priority_gate.has_live_pressure() {
                tokio::time::sleep(Duration::from_millis(15)).await;
                if is_stale(&state_bg, &cancel_flag) {
                    break;
                }
            }
            let Ok(permit) = state_bg.prefetch_sem.clone().acquire_owned().await else {
                break;
            };
            if is_stale(&state_bg, &cancel_flag) {
                drop(permit);
                break;
            }
            let st = Arc::clone(&state_bg);
            let rt = Arc::clone(&runtime);
            let cancel_c = Arc::clone(&cancel_flag);
            tokio::spawn(async move {
                let _hold = permit;
                if cancel_c.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(exp_gen) = expected_vp_gen
                    && st.viewport.get().is_some_and(|v| v.generation > exp_gen)
                {
                    return;
                }
                if resolve_or_render_tile(
                    &st,
                    &rt,
                    TileRenderRequest {
                        source,
                        date_spec: ds,
                        z,
                        x,
                        y,
                        format,
                        policy,
                        fallback_levels,
                        max_date_diff_days: req.max_diff,
                        lock_zoom: req.lock_zoom,
                        zoom_offset,
                        allow_default_layer_fallback: policy != DateMatchPolicy::Exact,
                        provider_include: Vec::new(),
                        provider_exclude: Vec::new(),
                        jpeg_quality: quality,
                        tile_size,
                        use_priority_gate: false, // background prefetch never occupies live PriorityGate slots
                    },
                )
                .await
                .is_ok()
                {
                    st.metrics
                        .prefetch_tiles_warmed
                        .fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "scheduled_tiles": scheduled,
            "joint_bfs_scheduled": joint_bfs_scheduled,
            "neighbor_packets": neighbor_packets,
            "tile_size": tile_size,
        })),
    ))
}

fn expand_bbox_ring(bbox: BBox, margin_ratio: f64) -> gehi_core::Result<BBox> {
    if bbox.is_antimeridian_crossing() {
        return Ok(bbox);
    }
    let dx = (bbox.east - bbox.west).max(1e-5) * margin_ratio;
    let dy = (bbox.north - bbox.south).max(1e-5) * margin_ratio;
    let west = (bbox.west - dx).clamp(-180.0, 180.0);
    let east = (bbox.east + dx).clamp(-180.0, 180.0);
    let south = (bbox.south - dy).clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let north = (bbox.north + dy).clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    BBox::new(west, south, east, north)
}
