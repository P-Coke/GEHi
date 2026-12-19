pub mod admin;
pub mod jobs;
pub mod meta;
pub mod tiles;
pub mod wmts;

use crate::auth::require_token;
use crate::state::ServerState;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use gehi_core::{DateMatchPolicy, ErrorCode, GehiError, PackedDate, Result};
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};

/// Unified HTTP error wrapper converting [`GehiError`] into structured JSON + HTTP status.
pub struct ApiError(pub GehiError);

impl From<GehiError> for ApiError {
    fn from(value: GehiError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let err = self.0;
        let status = match err.code {
            ErrorCode::InvalidInput => StatusCode::BAD_REQUEST,
            ErrorCode::NoData => StatusCode::NOT_FOUND,
            ErrorCode::BudgetExceeded => StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Network | ErrorCode::Protocol => StatusCode::BAD_GATEWAY,
            ErrorCode::Io => StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Cancelled => {
                StatusCode::from_u16(499).unwrap_or(StatusCode::REQUEST_TIMEOUT)
            }
        };
        (
            status,
            Json(serde_json::json!({
                "ok": false,
                "error": {
                    "code": err.code.as_str(),
                    "message": err.message,
                    "retryable": err.retryable,
                    "hint": err.hint,
                    "details": err.details,
                }
            })),
        )
            .into_response()
    }
}

/// Returns `true` strictly for local loopback browser origins (`localhost`, `127.0.0.1`, `[::1]`).
/// Blocks arbitrary third-party websites from invoking local tile/download/config endpoints via CORS.
fn is_loopback_origin(origin: &HeaderValue) -> bool {
    let Ok(s) = origin.to_str() else {
        return false;
    };
    let Some(rest) = s
        .strip_prefix("http://")
        .or_else(|| s.strip_prefix("https://"))
    else {
        return false;
    };
    if rest.contains('/') || rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    if let Some(after_v6) = rest.strip_prefix("[::1]") {
        return after_v6.is_empty()
            || after_v6
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let host = match rest.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            h
        }
        None => rest,
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

/// Request body limit (32 MiB) for AOI / inline-GeoJSON-heavy endpoints (`/api/plan`, `/api/jobs/*`).
pub const LARGE_JOB_BODY_LIMIT_BYTES: usize = 32 * 1024 * 1024;

/// Builds the full `axum::Router` for `gehi-server`.
pub fn build_router(state: Arc<ServerState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _req| {
            is_loopback_origin(origin)
        }))
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::HeaderName::from_static("x-gehi-token"),
        ]);

    // Allow larger JSON bodies (32 MiB) only on AOI / inline-GeoJSON planner & job routes so
    // complex QGIS vector layers never trip axum's default 2 MiB limit, while lightweight routes
    // keep the strict 2 MiB cap.
    let large_body_routes = Router::new()
        .route("/api/plan", post(jobs::post_plan))
        .route("/api/jobs/download", post(jobs::post_download_job))
        .route("/api/jobs/catalog", post(jobs::post_catalog_job))
        .route("/api/jobs/batch", post(jobs::post_batch_job))
        .layer(DefaultBodyLimit::max(LARGE_JOB_BODY_LIMIT_BYTES));

    Router::new()
        // High-speed tile stream & OGC WMTS 1.0.0 capabilities
        .route(
            "/tiles/{source}/{date}/{z}/{x}/{y_ext}",
            get(tiles::get_tile),
        )
        .route(
            "/wmts/{source}/{date}/WMTSCapabilities.xml",
            get(wmts::get_wmts_capabilities),
        )
        // Interactive metadata, viewport hint, identify, filmstrip, QA overlay, prefetch
        .route("/api/viewport", post(meta::post_viewport))
        .route("/api/dates", get(meta::get_dates))
        .route("/api/point-dates", get(meta::get_point_dates))
        .route("/api/identify", get(meta::get_identify))
        .route("/api/filmstrip/tile", get(meta::get_filmstrip_tile))
        .route("/api/qa-grid", get(meta::get_qa_grid))
        .route("/api/prefetch", post(meta::post_prefetch))
        // Background job inspection, cancellation & SSE progress stream
        .route("/api/jobs", get(jobs::list_jobs))
        .route("/api/jobs/{id}", get(jobs::get_job))
        .route("/api/jobs/{id}", delete(jobs::cancel_job))
        .route("/api/jobs/{id}/events", get(jobs::stream_job_events))
        // Diagnostics & runtime administration
        .route("/api/health", get(admin::get_health))
        .route("/api/metrics", get(admin::get_metrics))
        .route("/api/config", post(admin::post_config))
        .route("/api/cache/clear", post(admin::post_cache_clear))
        .merge(large_body_routes)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_token,
        ))
        .layer(cors)
        .with_state(state)
}

/// Parsed date path/query selector supporting `latest`, `YYYY-MM-DD`, or Wayback `r<release_num>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedDateSpec {
    Latest,
    Date(PackedDate),
    WaybackRelease(u32),
}

impl ParsedDateSpec {
    pub fn parse_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
            return Ok(Self::Latest);
        }
        if let Some(rest) = trimmed
            .strip_prefix('r')
            .or_else(|| trimmed.strip_prefix('R'))
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            let num = rest.parse::<u32>().map_err(|_| {
                GehiError::invalid_input(format!("Invalid Wayback release selector '{raw}'"))
            })?;
            return Ok(Self::WaybackRelease(num));
        }
        Ok(Self::Date(PackedDate::parse_iso(trimmed)?))
    }

    pub fn is_immutable(&self) -> bool {
        !matches!(self, Self::Latest)
    }

    pub fn as_date(&self) -> Option<PackedDate> {
        match self {
            Self::Date(d) => Some(*d),
            _ => None,
        }
    }

    pub fn as_release_num(&self) -> Option<u32> {
        match self {
            Self::WaybackRelease(n) => Some(*n),
            _ => None,
        }
    }

    pub fn cache_key(&self) -> String {
        match self {
            Self::Latest => "latest".to_owned(),
            Self::Date(d) => d.to_iso(),
            Self::WaybackRelease(n) => format!("r{n}"),
        }
    }
}

pub fn parse_policy_opt(raw: Option<&str>) -> Result<DateMatchPolicy> {
    match raw {
        Some(s) if !s.trim().is_empty() => DateMatchPolicy::parse_str(s),
        _ => Ok(DateMatchPolicy::OnOrBefore),
    }
}

pub fn split_csv_opt(raw: Option<&str>) -> Vec<String> {
    match raw {
        Some(s) => s
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        None => Vec::new(),
    }
}
