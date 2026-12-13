use crate::routes::{ApiError, ParsedDateSpec, parse_policy_opt, split_csv_opt};
use crate::state::{CachedTilePayload, RenderedTileKey, RuntimeEngines, ServerState, TileSource};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use gehi_core::provider::{WaybackTile, WaybackTileQuery};
use gehi_core::{DateMatchPolicy, GehiError, Result, XyzOutputFormat, XyzRenderOptions};
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[derive(Debug, Default, Deserialize)]
pub struct TileQueryParams {
    pub policy: Option<String>,
    pub fallback: Option<u8>,
    pub max_diff: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: Option<i8>,
    pub default_fallback: Option<bool>,
    pub provider_inc: Option<String>,
    pub provider_exc: Option<String>,
    pub quality: Option<u8>,
    pub tile_size: Option<u32>,
}

/// Parses `{y}.{ext}` segment (e.g., `"123.auto"`, `"123.jpg"`, `"123.png"`).
fn parse_y_and_ext(y_ext: &str) -> Result<(u32, XyzOutputFormat)> {
    let (y_str, ext_str) = y_ext.rsplit_once('.').ok_or_else(|| {
        GehiError::invalid_input(format!(
            "Invalid tile path segment '{y_ext}'; expected '{{y}}.{{auto|jpg|png}}'"
        ))
    })?;
    let y = y_str.parse::<u32>().map_err(|_| {
        GehiError::invalid_input(format!("Invalid tile y coordinate '{y_str}' in '{y_ext}'"))
    })?;
    let fmt = XyzOutputFormat::parse_str(ext_str)?;
    Ok((y, fmt))
}

/// Structured request for [`resolve_or_render_tile`], preventing positional argument drift
/// and ensuring every cache-relevant parameter is carried into [`RenderedTileKey`].
#[derive(Debug, Clone)]
pub struct TileRenderRequest {
    pub source: TileSource,
    pub date_spec: ParsedDateSpec,
    pub z: u8,
    pub x: u32,
    pub y: u32,
    pub format: XyzOutputFormat,
    pub policy: DateMatchPolicy,
    pub fallback_levels: u8,
    pub max_date_diff_days: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: i8,
    pub allow_default_layer_fallback: bool,
    pub provider_include: Vec<String>,
    pub provider_exclude: Vec<String>,
    pub jpeg_quality: u8,
    pub tile_size: u32,
    pub use_priority_gate: bool,
}

/// Shared tile-rendering + rendered-L1 Single-Flight execution used by both `GET /tiles/...`
/// and background `POST /api/prefetch`.
pub async fn resolve_or_render_tile(
    state: &ServerState,
    runtime: &Arc<RuntimeEngines>,
    req: TileRenderRequest,
) -> Result<(Arc<CachedTilePayload>, bool)> {
    let TileRenderRequest {
        source,
        date_spec,
        z,
        x,
        y,
        format,
        policy,
        fallback_levels,
        max_date_diff_days,
        lock_zoom,
        zoom_offset,
        allow_default_layer_fallback,
        provider_include,
        provider_exclude,
        jpeg_quality,
        tile_size,
        use_priority_gate,
    } = req;

    if tile_size != 256 && tile_size != 512 {
        return Err(GehiError::invalid_input(format!(
            "Unsupported tile_size {tile_size}; expected 256 or 512"
        )));
    }
    let providers_key = if provider_include.is_empty() && provider_exclude.is_empty() {
        String::new()
    } else {
        format!(
            "+{}|-{}",
            provider_include.join(","),
            provider_exclude.join(",")
        )
    };

    let key = RenderedTileKey {
        source,
        date_spec: date_spec.cache_key(),
        policy_tag: RenderedTileKey::policy_to_tag(policy),
        fallback_levels,
        max_date_diff_days,
        lock_zoom,
        zoom_offset,
        allow_default_layer_fallback,
        providers_key,
        z,
        x,
        y,
        tile_size,
        format,
        quality: jpeg_quality,
    };

    // L1 hit fast path: zero queueing, bypasses PriorityGate completely.
    if let Some(hit) = runtime.rendered_cache.get(&key).await {
        state.metrics.tile_l1_hits.fetch_add(1, Ordering::Relaxed);
        return Ok((hit, true));
    }

    // Center-first priority scheduling on L1 cache miss when a client viewport hint is active.
    // Degrades cleanly to zero-overhead direct passthrough if /api/viewport has not been called.
    let _gate_permit = if use_priority_gate {
        if let Some(priority) = state.viewport.tile_priority_key(z, x, y) {
            let permit = state.priority_gate.acquire(priority).await;
            // Re-check L1 in case background prefetch or an identical in-flight tile filled it.
            if let Some(hit) = runtime.rendered_cache.get(&key).await {
                state.metrics.tile_l1_hits.fetch_add(1, Ordering::Relaxed);
                return Ok((hit, true));
            }
            Some(permit)
        } else {
            None
        }
    } else {
        None
    };

    let did_compute = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let did_compute_c = Arc::clone(&did_compute);
    let runtime_c = Arc::clone(runtime);
    let metrics_c = Arc::clone(&state.metrics);

    let payload = runtime
        .rendered_cache
        .try_get_with(key, async move {
            did_compute_c.store(true, Ordering::Relaxed);
            let started = Instant::now();

            let encoded = match source {
                TileSource::Wayback => {
                    metrics_c
                        .wayback_passthrough_tiles
                        .fetch_add(1, Ordering::Relaxed);
                    let wb_query = WaybackTileQuery {
                        release_num: date_spec.as_release_num(),
                        target_date: date_spec.as_date(),
                        match_policy: policy,
                        max_date_diff_days,
                    };
                    runtime_c
                        .wayback
                        .fetch_xyz_tile_with_query(
                            &wb_query,
                            WaybackTile { z, x, y },
                            tile_size,
                            format,
                            jpeg_quality,
                        )
                        .await?
                }
                TileSource::Google | TileSource::GoogleDefault => {
                    let opts = XyzRenderOptions {
                        target_date: date_spec.as_date(),
                        match_policy: policy,
                        fallback_levels,
                        max_date_diff_days,
                        source_zoom_override: lock_zoom,
                        zoom_offset,
                        allow_default_layer_fallback,
                        default_layer_only: matches!(source, TileSource::GoogleDefault),
                        provider_include,
                        provider_exclude,
                        output_format: format,
                        jpeg_quality,
                        tile_size,
                    };
                    runtime_c
                        .engine
                        .render_xyz_tile_with_options(z, x, y, &opts)
                        .await?
                }
            };

            metrics_c.record_render_us(started.elapsed().as_micros() as u64);

            Ok::<Arc<CachedTilePayload>, GehiError>(Arc::new(CachedTilePayload {
                bytes: Bytes::from(encoded.bytes),
                content_type: encoded.content_type,
                actual_dates_header: encoded.actual_dates.join(","),
                source_tiles: encoded.source_tiles,
                min_got_level: encoded.min_got_level,
                max_got_level: encoded.max_got_level,
                used_default_layer: encoded.used_default_layer,
                has_transparency: encoded.has_transparency,
            }))
        })
        .await
        .map_err(|arc_err| (*arc_err).clone())?;

    let was_hit = !did_compute.load(Ordering::Relaxed);
    if was_hit {
        state.metrics.tile_l1_hits.fetch_add(1, Ordering::Relaxed);
    } else {
        state.metrics.tile_l1_misses.fetch_add(1, Ordering::Relaxed);
    }
    Ok((payload, was_hit))
}

/// `GET /tiles/{source}/{date}/{z}/{x}/{y}.{auto|jpg|png}`
pub async fn get_tile(
    State(state): State<Arc<ServerState>>,
    Path((source_raw, date_raw, z, x, y_ext)): Path<(String, String, u8, u32, String)>,
    Query(q): Query<TileQueryParams>,
) -> std::result::Result<Response, ApiError> {
    state.metrics.tile_requests.fetch_add(1, Ordering::Relaxed);

    let source = TileSource::parse_str(&source_raw)?;
    let date_spec = ParsedDateSpec::parse_str(&date_raw)?;
    let (y, format) = parse_y_and_ext(&y_ext)?;
    let policy = parse_policy_opt(q.policy.as_deref())?;
    let fallback_levels = q.fallback.unwrap_or(6).min(8);
    let zoom_offset = q.zoom_offset.unwrap_or(0).clamp(-4, 2);
    let allow_default_layer_fallback = q
        .default_fallback
        .unwrap_or(policy != DateMatchPolicy::Exact);
    let provider_include = split_csv_opt(q.provider_inc.as_deref());
    let provider_exclude = split_csv_opt(q.provider_exc.as_deref());
    let quality = q
        .quality
        .unwrap_or(state.default_jpeg_quality)
        .clamp(40, 100);
    let tile_size = q.tile_size.unwrap_or(256);

    let runtime = state.runtime();
    let (payload, was_hit) = resolve_or_render_tile(
        &state,
        &runtime,
        TileRenderRequest {
            source,
            date_spec: date_spec.clone(),
            z,
            x,
            y,
            format,
            policy,
            fallback_levels,
            max_date_diff_days: q.max_diff,
            lock_zoom: q.lock_zoom,
            zoom_offset,
            allow_default_layer_fallback,
            provider_include,
            provider_exclude,
            jpeg_quality: quality,
            tile_size,
            use_priority_gate: true,
        },
    )
    .await?;

    let mut resp = (StatusCode::OK, payload.bytes.clone()).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(payload.content_type),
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
    headers.insert(
        header::HeaderName::from_static("x-gehi-cache"),
        HeaderValue::from_static(if was_hit { "HIT" } else { "MISS" }),
    );
    if !payload.actual_dates_header.is_empty()
        && let Ok(hv) = HeaderValue::from_str(&payload.actual_dates_header)
    {
        headers.insert(header::HeaderName::from_static("x-gehi-actual-dates"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&payload.source_tiles.to_string()) {
        headers.insert(header::HeaderName::from_static("x-gehi-source-tiles"), hv);
    }
    if let Some(min_l) = payload.min_got_level
        && let Ok(hv) = HeaderValue::from_str(&min_l.to_string())
    {
        headers.insert(header::HeaderName::from_static("x-gehi-min-level"), hv);
    }
    if let Some(max_l) = payload.max_got_level
        && let Ok(hv) = HeaderValue::from_str(&max_l.to_string())
    {
        headers.insert(header::HeaderName::from_static("x-gehi-max-level"), hv);
    }
    headers.insert(
        header::HeaderName::from_static("x-gehi-default-layer"),
        HeaderValue::from_static(if payload.used_default_layer {
            "true"
        } else {
            "false"
        }),
    );
    headers.insert(
        header::HeaderName::from_static("x-gehi-tile-size"),
        HeaderValue::from_static(if tile_size == 512 { "512" } else { "256" }),
    );

    Ok(resp)
}
