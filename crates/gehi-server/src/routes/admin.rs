use crate::API_VERSION;
use crate::routes::ApiError;
use crate::state::ServerState;
use axum::Json;
use axum::extract::State;
use gehi_core::{CacheClearScope, CacheMode, EgressConfig, GehiError};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// `GET /api/health`
pub async fn get_health(
    State(state): State<Arc<ServerState>>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let runtime = state.runtime();
    Ok(Json(serde_json::json!({
        "ok": true,
        "status": "ok",
        "api_version": API_VERSION,
        "gehi_version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "dbroot_ready": runtime.dbroot_ready.load(Ordering::Relaxed),
        "wayback_ready": runtime.wayback_ready.load(Ordering::Relaxed),
        "cache_mode": runtime.config.cache.mode,
        "egress_count": runtime.config.egresses.len(),
    })))
}

/// `GET /api/metrics`
pub async fn get_metrics(
    State(state): State<Arc<ServerState>>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let runtime = state.runtime();
    let server = state.metrics.snapshot(&runtime);
    let engine = runtime.engine.metrics();
    let cache = runtime.engine.cache_stats().await?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "server": server,
        "engine": engine,
        "cache": cache,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ConfigUpdateRequest {
    pub proxies: Option<Vec<String>>,
    pub include_direct: Option<bool>,
    pub no_proxy: Option<bool>,
    pub connections: Option<usize>,
    pub timeout_secs: Option<u64>,
    pub cache_mode: Option<String>,
    pub cache_dir: Option<PathBuf>,
    pub max_cache_gb: Option<f64>,
    pub l1_decoded_tile_mb: Option<u64>,
}

/// `POST /api/config` — atomically rebuilds the active `GehiEngine` + `WaybackClient`
/// with updated proxy pool / cache settings without restarting `gehi serve`.
pub async fn post_config(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<ConfigUpdateRequest>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);
    let mut cfg = state.runtime().config.clone();

    if let Some(timeout) = req.timeout_secs {
        if timeout == 0 {
            return Err(ApiError(GehiError::invalid_input(
                "timeout_secs must be >= 1",
            )));
        }
        cfg.timeout_secs = timeout;
    }

    if let Some(ref mode_str) = req.cache_mode {
        cfg.cache.mode = match mode_str
            .trim()
            .to_ascii_lowercase()
            .replace('-', "_")
            .as_str()
        {
            "meta" | "meta_only" => CacheMode::MetaOnly,
            "full" => CacheMode::Full,
            "off" => CacheMode::Off,
            other => {
                return Err(ApiError(GehiError::invalid_input(format!(
                    "Unknown cache_mode '{other}'; expected meta, full, or off"
                ))));
            }
        };
    }
    if let Some(dir) = req.cache_dir {
        cfg.cache.dir = dir;
    }
    if let Some(gb) = req.max_cache_gb {
        if !gb.is_finite() || gb <= 0.0 {
            return Err(ApiError(GehiError::invalid_input(
                "max_cache_gb must be positive and finite",
            )));
        }
        cfg.cache.max_tile_cache_bytes = (gb * 1024.0 * 1024.0 * 1024.0).round() as u64;
    }
    if let Some(decoded_mb) = req.l1_decoded_tile_mb {
        cfg.l1_decoded_tile_mb = decoded_mb;
    }

    let conn_count = req
        .connections
        .map(|c| c.clamp(1, 16))
        .unwrap_or_else(|| cfg.egresses.first().map_or(8, |e| e.connections));

    let has_non_empty_proxies = req
        .proxies
        .as_ref()
        .is_some_and(|list| list.iter().any(|p| !p.trim().is_empty()));

    if req.no_proxy == Some(true) && has_non_empty_proxies {
        return Err(ApiError(GehiError::invalid_input(
            "Conflicting config update: cannot set no_proxy=true alongside non-empty proxies",
        )));
    }

    if let Some(no_proxy) = req.no_proxy {
        cfg.disable_system_proxy = no_proxy;
        if no_proxy {
            let mut direct = EgressConfig::direct();
            direct.connections = conn_count;
            cfg.egresses = vec![direct];
        }
    } else if has_non_empty_proxies {
        // Explicit proxies in a partial update re-enable proxy routing even if previously in no_proxy mode.
        cfg.disable_system_proxy = false;
    }

    if !cfg.disable_system_proxy
        && let Some(proxies) = req.proxies
    {
        let mut egresses = Vec::new();
        let mut include_direct = req.include_direct.unwrap_or(false);
        for (idx, raw) in proxies.into_iter().enumerate() {
            let trimmed = raw.trim().to_owned();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("direct") {
                include_direct = true;
                continue;
            }
            let mut eg = EgressConfig::with_proxy(format!("proxy-{}", idx + 1), trimmed);
            eg.connections = conn_count;
            egresses.push(eg);
        }
        if include_direct || egresses.is_empty() {
            let mut direct = EgressConfig::direct();
            direct.connections = conn_count;
            egresses.insert(0, direct);
        }
        cfg.egresses = egresses;
    } else if req.connections.is_some() {
        for eg in &mut cfg.egresses {
            eg.connections = conn_count;
        }
    }

    let egress_count = cfg.egresses.len();
    let cache_mode = cfg.cache.mode;
    let no_proxy = cfg.disable_system_proxy;
    state.rebuild_engines(cfg).await?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "egress_count": egress_count,
        "cache_mode": cache_mode,
        "no_proxy": no_proxy,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct CacheClearRequest {
    pub scope: Option<String>,
}

/// `POST /api/cache/clear`
pub async fn post_cache_clear(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CacheClearRequest>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);
    let runtime = state.runtime();
    let scope_raw = req.scope.as_deref().unwrap_or("all");

    match scope_raw.trim().to_ascii_lowercase().as_str() {
        "rendered" => {
            runtime.rendered_cache.invalidate_all();
        }
        "all" => {
            runtime.rendered_cache.invalidate_all();
            runtime.engine.cache_clear(CacheClearScope::All).await?;
        }
        "tiles" => {
            runtime.rendered_cache.invalidate_all();
            runtime.engine.cache_clear(CacheClearScope::Tiles).await?;
        }
        "packets" | "meta" => {
            runtime.rendered_cache.invalidate_all();
            runtime.engine.cache_clear(CacheClearScope::Packets).await?;
        }
        "dbroot" => {
            runtime.engine.cache_clear(CacheClearScope::DbRoot).await?;
        }
        "negative" => {
            runtime
                .engine
                .cache_clear(CacheClearScope::Negative)
                .await?;
        }
        other => {
            return Err(ApiError(GehiError::invalid_input(format!(
                "Unknown cache clear scope '{other}'; expected all, rendered, tiles, packets, dbroot, or negative"
            ))));
        }
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "cleared": scope_raw,
    })))
}
