use crate::state::ServerState;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

/// Middleware enforcing optional local auth token via `X-GEHi-Token`, `Authorization: Bearer`,
/// or `?token=` query parameter (needed for QGIS native C++ XYZ URL templates).
pub async fn require_token(
    State(state): State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    let Some(ref expected) = state.auth_token else {
        return next.run(req).await;
    };

    let provided = extract_header_token(&req).or_else(|| extract_query_token(&req));
    match provided {
        Some(tok) if constant_time_eq(tok.as_bytes(), expected.as_bytes()) => next.run(req).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "ok": false,
                "error": {
                    "code": "GEHI_UNAUTHORIZED",
                    "message": "Missing or invalid GEHi server auth token",
                    "hint": "Provide the handshake token via X-GEHi-Token header, Authorization: Bearer <token>, or ?token=<token> query parameter."
                }
            })),
        )
            .into_response(),
    }
}

fn extract_header_token(req: &Request) -> Option<&str> {
    if let Some(val) = req.headers().get("x-gehi-token")
        && let Ok(s) = val.to_str()
    {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if let Some(val) = req.headers().get(axum::http::header::AUTHORIZATION)
        && let Ok(s) = val.to_str()
        && let Some(rest) = s
            .strip_prefix("Bearer ")
            .or_else(|| s.strip_prefix("bearer "))
    {
        let trimmed = rest.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

fn extract_query_token(req: &Request) -> Option<&str> {
    let query = req.uri().query()?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "token"
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
