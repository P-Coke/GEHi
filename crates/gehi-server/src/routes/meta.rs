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
    Aoi, AvailabilityOptions, BBox, DateMatchPolicy, GehiError, ImagerySource, MAX_LEVEL,
    PackedDate, XyzOutputFormat, XyzRenderOptions,
};
use serde::{Deserialize, Serialize};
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

    let google_val = match google_res {
        Some(Ok(mut avail)) => {
            runtime.dbroot_ready.store(true, Ordering::Relaxed);
            if min_coverage > 0.0 {
                avail.dates.retain(|d| d.coverage_ratio >= min_coverage);
            }
            Some(avail)
        }
        Some(Err(err)) => return Err(ApiError(err)),
        None => None,
    };

    let wayback_val = match wayback_res {
        Some(Ok(avail)) => {
            runtime.wayback_ready.store(true, Ordering::Relaxed);
            Some(avail)
        }
        Some(Err(err)) => return Err(ApiError(err)),
        None => None,
    };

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
                coverage_ratio: 1.0,
                tile_count: None,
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
