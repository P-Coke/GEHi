use crate::egress::allowlist::validate_wayback_url;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Computes a deterministic, redacted SHA-256 hex key for an egress slot's proxy URL
/// (or `"direct"` when no proxy is configured) so raw proxy credentials are never persisted.
pub fn egress_proxy_key(proxy_url: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(proxy_url.unwrap_or("direct").as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Redacts `user:pass@` or `user@` credentials from a proxy URL while keeping scheme, host, and port readable.
pub fn redact_proxy_url(raw: &str) -> String {
    if let Some(scheme_idx) = raw.find("://") {
        let auth_start = scheme_idx + 3;
        let rest = &raw[auth_start..];
        let auth_end_rel = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end_rel];
        if let Some(at_rel) = authority.rfind('@') {
            let mut out = String::with_capacity(raw.len());
            out.push_str(&raw[..auth_start]);
            out.push_str("***");
            out.push_str(&rest[at_rel..]);
            return out;
        }
        return raw.to_string();
    }

    // Handle schemeless proxy strings such as `user:pass@proxy.example.com:8080`.
    let auth_end = raw.find(['/', '?', '#']).unwrap_or(raw.len());
    if let Some(at_pos) = raw[..auth_end].rfind('@') {
        let mut out = String::with_capacity(raw.len());
        out.push_str("***");
        out.push_str(&raw[at_pos..]);
        return out;
    }

    raw.to_string()
}

fn redact_urls_in_text(text: &str) -> String {
    if !text.contains('@') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(rel_scheme) = text[cursor..].find("://") {
        let auth_start = cursor + rel_scheme + 3;
        out.push_str(&text[cursor..auth_start]);
        let rest = &text[auth_start..];
        let auth_end_rel = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '/' | '?' | '#' | ')' | ']' | '}' | '"' | '\'' | ',' | ';'
                    )
            })
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end_rel];
        if let Some(at_rel) = authority.rfind('@') {
            out.push_str("***");
            out.push_str(&authority[at_rel..]);
        } else {
            out.push_str(authority);
        }
        cursor = auth_start + auth_end_rel;
    }
    out.push_str(&text[cursor..]);
    out
}

pub(super) fn sanitize_error_text(text: &str, proxy_url: Option<&str>) -> String {
    let replaced = if let Some(raw_proxy) = proxy_url {
        let redacted = redact_proxy_url(raw_proxy);
        if redacted != raw_proxy && text.contains(raw_proxy) {
            text.replace(raw_proxy, &redacted)
        } else {
            text.to_string()
        }
    } else {
        text.to_string()
    };
    redact_urls_in_text(&replaced)
}

/// Detects HTTP 200 HTML soft-block pages (CAPTCHA / sorry pages) when binary payloads are expected.
pub fn is_html_soft_block(content_type: Option<&str>, body: &[u8]) -> bool {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("text/html") || lower.contains("application/xhtml") {
            return true;
        }
    }

    // Strip optional UTF-8 BOM and leading ASCII whitespace.
    let mut slice = body;
    if let Some(stripped) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = stripped;
    }
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }

    let head_len = slice.len().min(32);
    let head: Vec<u8> = slice[..head_len]
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();

    head.starts_with(b"<!doctype")
        || head.starts_with(b"<html")
        || head.starts_with(b"<head")
        || head.starts_with(b"<body")
        || head.starts_with(b"<!--")
}

pub(super) fn resolve_safe_wayback_redirect(
    current_url: &str,
    location: &str,
    allow_custom_hosts: bool,
) -> Option<String> {
    let base = url::Url::parse(current_url).ok()?;
    let target = base.join(location.trim()).ok()?;
    if base.host_str() == Some("wayback.maptiles.arcgis.com")
        && target.host_str() == Some("wayback.maptiles.arcgis.com")
        && validate_wayback_url(target.as_str()).is_ok()
    {
        return Some(target.into());
    }
    if allow_custom_hosts
        && base.host_str() == target.host_str()
        && base.port_or_known_default() == target.port_or_known_default()
        && target.path().contains("/tile/")
    {
        return Some(target.into());
    }
    None
}

pub(super) fn should_rebuild_client(err: &wreq::Error) -> bool {
    if err.is_tls() || err.is_connection_reset() {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("goaway")
        || msg.contains("tls")
        || msg.contains("broken pipe")
        || msg.contains("connection closed")
}
