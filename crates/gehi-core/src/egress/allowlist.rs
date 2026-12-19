use crate::error::{GehiError, Result};
use url::Url;

const MAX_QT_PATH_LEN: usize = 31; // root '0' + up to MAX_LEVEL (30) quadrant digits
const MAX_WAYBACK_ZOOM: u8 = 23;

/// Strictly validates that `raw_url` targets a permitted Google Earth Keyhole or Esri World
/// Imagery Wayback endpoint over HTTPS on port 443, with no userinfo, no fragment, and canonical
/// path/query.
///
/// Permitted Google Earth Keyhole forms:
/// 1. `https://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto`
/// 2. `https://khmdb.google.com/flatfile?db=tm&qp-{path}-q.{epoch}`
/// 3. `https://khmdb.google.com/flatfile?db=tm&f1-{path}-i.{epoch}-{hex}`
/// 4. `https://kh.google.com/flatfile?f1-{path}-i.{epoch}`
///
/// Permitted Esri World Imagery Wayback forms:
/// 5. `https://s3-us-west-2.amazonaws.com/config.maptiles.arcgis.com/waybackconfig.json`
/// 6. `https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/...`
/// 7. `https://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_...`
pub fn validate_google_url(raw_url: &str) -> Result<()> {
    let parsed = parse_canonical_https_443(raw_url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| reject(raw_url, "missing host"))?;
    let path = parsed.path();

    match host {
        "khmdb.google.com" => {
            reject_percent(raw_url)?;
            let query = parsed
                .query()
                .ok_or_else(|| reject(raw_url, "missing required query string"))?;
            validate_khmdb(raw_url, path, query)
        }
        "kh.google.com" => {
            reject_percent(raw_url)?;
            let query = parsed
                .query()
                .ok_or_else(|| reject(raw_url, "missing required query string"))?;
            validate_kh(raw_url, path, query)
        }
        "s3-us-west-2.amazonaws.com"
        | "wayback.maptiles.arcgis.com"
        | "metadata.maptiles.arcgis.com" => {
            validate_wayback_parsed(raw_url, host, path, parsed.query())
        }
        _ => Err(reject(
            raw_url,
            "host is not in Google Keyhole or Esri Wayback allowlist",
        )),
    }
}

/// Strictly validates that `raw_url` targets one of the permitted Esri World Imagery Wayback
/// endpoints over HTTPS on port 443.
pub fn validate_wayback_url(raw_url: &str) -> Result<()> {
    let parsed = parse_canonical_https_443(raw_url)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| reject(raw_url, "missing host"))?;
    let path = parsed.path();
    validate_wayback_parsed(raw_url, host, path, parsed.query())
}

fn parse_canonical_https_443(raw_url: &str) -> Result<Url> {
    if raw_url.is_empty()
        || !raw_url.is_ascii()
        || raw_url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(reject(
            raw_url,
            "URL must be non-empty ASCII without whitespace or control characters",
        ));
    }

    // Reject fragments, userinfo markers, or backslashes up front.
    if raw_url.contains('#') || raw_url.contains('@') || raw_url.contains('\\') {
        return Err(reject(
            raw_url,
            "URL contains forbidden characters (#, @, or \\)",
        ));
    }

    if !raw_url.starts_with("https://") {
        return Err(reject(raw_url, "only HTTPS scheme is allowed"));
    }

    // Reject path traversal or duplicate slashes after "https://".
    let after_scheme = &raw_url["https://".len()..];
    if after_scheme.contains("//") || after_scheme.contains("/.") {
        return Err(reject(
            raw_url,
            "non-canonical path segments are not allowed",
        ));
    }

    let parsed = Url::parse(raw_url).map_err(|e| reject(raw_url, &format!("invalid URL: {e}")))?;

    if parsed.scheme() != "https" {
        return Err(reject(raw_url, "scheme must be https"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(reject(raw_url, "userinfo is not permitted"));
    }
    if parsed.fragment().is_some() {
        return Err(reject(raw_url, "URL fragments are not permitted"));
    }
    if parsed.port_or_known_default() != Some(443) {
        return Err(reject(raw_url, "only port 443 is permitted"));
    }
    if let Some(port) = parsed.port()
        && port != 443
    {
        return Err(reject(raw_url, "only port 443 is permitted"));
    }

    Ok(parsed)
}

fn reject_percent(raw_url: &str) -> Result<()> {
    if raw_url.contains('%') {
        return Err(reject(raw_url, "URL contains forbidden character (%)"));
    }
    Ok(())
}

fn validate_wayback_parsed(
    raw_url: &str,
    host: &str,
    path: &str,
    query: Option<&str>,
) -> Result<()> {
    if path.contains('%') {
        return Err(reject(raw_url, "percent-encoding is not permitted in path"));
    }

    match host {
        "s3-us-west-2.amazonaws.com" => {
            reject_percent(raw_url)?;
            if path != "/config.maptiles.arcgis.com/waybackconfig.json" {
                return Err(reject(
                    raw_url,
                    "unsupported path on s3-us-west-2.amazonaws.com",
                ));
            }
            if query.is_some() {
                return Err(reject(
                    raw_url,
                    "waybackconfig.json does not permit query parameters",
                ));
            }
            Ok(())
        }
        "wayback.maptiles.arcgis.com" => {
            reject_percent(raw_url)?;
            validate_wayback_maptiles(raw_url, path, query)
        }
        "metadata.maptiles.arcgis.com" => validate_wayback_metadata(raw_url, path, query),
        _ => Err(reject(raw_url, "host is not in Esri Wayback allowlist")),
    }
}

fn validate_wayback_maptiles(raw_url: &str, path: &str, query: Option<&str>) -> Result<()> {
    let rest = path
        .strip_prefix("/arcgis/rest/services/World_Imagery/")
        .or_else(|| path.strip_prefix("/arcgis/rest/services/world_imagery/"))
        .ok_or_else(|| {
            reject(
                raw_url,
                "wayback.maptiles.arcgis.com path must start with /arcgis/rest/services/World_Imagery/",
            )
        })?;

    // Permitted forms:
    // - MapServer/tile/{release}/{z}/{y}/{x}
    // - MapServer/tilemap/{release}/{z}/{y}/{x} (optional ?f=json)
    // - WMTS/1.0.0/default028mm/MapServer/tile/{release}/{z}/{y}/{x}
    let (is_tilemap, coords_str) = if let Some(s) = rest
        .strip_prefix("MapServer/tile/")
        .or_else(|| rest.strip_prefix("mapserver/tile/"))
        .or_else(|| rest.strip_prefix("WMTS/1.0.0/default028mm/MapServer/tile/"))
        .or_else(|| rest.strip_prefix("wmts/1.0.0/default028mm/mapserver/tile/"))
    {
        (false, s)
    } else if let Some(s) = rest
        .strip_prefix("MapServer/tilemap/")
        .or_else(|| rest.strip_prefix("mapserver/tilemap/"))
    {
        (true, s)
    } else {
        return Err(reject(
            raw_url,
            "unsupported World_Imagery subpath on wayback.maptiles.arcgis.com",
        ));
    };

    if is_tilemap {
        if let Some(q) = query
            && q != "f=json"
        {
            return Err(reject(
                raw_url,
                "unexpected query parameters on tilemap endpoint",
            ));
        }
    } else if query.is_some() {
        return Err(reject(
            raw_url,
            "tile endpoint does not permit query parameters",
        ));
    }

    let parts: Vec<&str> = coords_str.split('/').collect();
    if is_tilemap {
        if parts.len() != 4 && parts.len() != 6 {
            return Err(reject(
                raw_url,
                "wayback tilemap path must have {release}/{z}/{y}/{x} or {release}/{z}/{y}/{x}/{width}/{height}",
            ));
        }
    } else if parts.len() != 4 {
        return Err(reject(
            raw_url,
            "wayback tile path must have {release}/{z}/{y}/{x}",
        ));
    }

    validate_positive_u32(raw_url, parts[0], "release_num")?;
    let z = validate_non_negative_u32(raw_url, parts[1], "z")?;
    if z > u32::from(MAX_WAYBACK_ZOOM) {
        return Err(reject(raw_url, "wayback zoom level out of range (0..=23)"));
    }
    validate_non_negative_u32(raw_url, parts[2], "y")?;
    validate_non_negative_u32(raw_url, parts[3], "x")?;
    if parts.len() == 6 {
        let w = validate_positive_u32(raw_url, parts[4], "width")?;
        let h = validate_positive_u32(raw_url, parts[5], "height")?;
        if w > 64 || h > 64 {
            return Err(reject(
                raw_url,
                "wayback tilemap block width/height out of range (1..=64)",
            ));
        }
    }
    Ok(())
}

fn validate_wayback_metadata(raw_url: &str, path: &str, _query: Option<&str>) -> Result<()> {
    let rest = path
        .strip_prefix("/arcgis/rest/services/World_Imagery_Metadata_")
        .ok_or_else(|| {
            reject(
                raw_url,
                "metadata.maptiles.arcgis.com path must start with /arcgis/rest/services/World_Imagery_Metadata_",
            )
        })?;

    // Expect e.g. `2024_r05/MapServer/{layer}/query` or `2024_r05/MapServer/{layer}` or `2024_r05/MapServer`
    let (service_suffix, after_service) = rest
        .split_once('/')
        .ok_or_else(|| reject(raw_url, "malformed World_Imagery_Metadata service path"))?;

    if service_suffix.is_empty()
        || !service_suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(reject(
            raw_url,
            "invalid World_Imagery_Metadata service identifier",
        ));
    }

    if after_service == "MapServer" || after_service == "mapserver" {
        return Ok(());
    }

    let layer_rest = after_service
        .strip_prefix("MapServer/")
        .or_else(|| after_service.strip_prefix("mapserver/"))
        .ok_or_else(|| reject(raw_url, "metadata service path must target MapServer"))?;

    let parts: Vec<&str> = layer_rest.split('/').collect();
    match parts.as_slice() {
        [layer_id] => {
            validate_non_negative_u32(raw_url, layer_id, "layer_id")?;
            Ok(())
        }
        [layer_id, "query"] => {
            validate_non_negative_u32(raw_url, layer_id, "layer_id")?;
            Ok(())
        }
        _ => Err(reject(
            raw_url,
            "unsupported World_Imagery_Metadata MapServer subpath",
        )),
    }
}

fn validate_non_negative_u32(raw_url: &str, s: &str, field: &str) -> Result<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(reject(raw_url, &format!("invalid {field} digits")));
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(reject(
            raw_url,
            &format!("{field} must not have leading zeros"),
        ));
    }
    s.parse::<u32>()
        .map_err(|_| reject(raw_url, &format!("{field} out of u32 range")))
}

fn validate_khmdb(raw_url: &str, path: &str, query: &str) -> Result<()> {
    match path {
        "/dbRoot.v5" => {
            if query == "db=tm&hl=en&gl=us&output=proto" {
                Ok(())
            } else {
                Err(reject(raw_url, "unexpected dbRoot.v5 query parameters"))
            }
        }
        "/flatfile" => {
            let rest = query
                .strip_prefix("db=tm&")
                .ok_or_else(|| reject(raw_url, "khmdb flatfile query must start with db=tm&"))?;

            if let Some(qp_body) = rest.strip_prefix("qp-") {
                let (qt_path, epoch_str) = qp_body
                    .split_once("-q.")
                    .ok_or_else(|| reject(raw_url, "malformed qp flatfile query"))?;
                validate_qt_path(raw_url, qt_path)?;
                validate_positive_u32(raw_url, epoch_str, "epoch")?;
                Ok(())
            } else if let Some(f1_body) = rest.strip_prefix("f1-") {
                let (qt_path, epoch_and_hex) = f1_body
                    .split_once("-i.")
                    .ok_or_else(|| reject(raw_url, "malformed historical f1 flatfile query"))?;
                let (epoch_str, hex_str) = epoch_and_hex
                    .split_once('-')
                    .ok_or_else(|| reject(raw_url, "historical f1 query must include -{hex}"))?;
                validate_qt_path(raw_url, qt_path)?;
                validate_positive_u32(raw_url, epoch_str, "epoch")?;
                validate_packed_date_hex(raw_url, hex_str)?;
                Ok(())
            } else {
                Err(reject(raw_url, "unsupported khmdb flatfile asset prefix"))
            }
        }
        _ => Err(reject(raw_url, "unsupported path on khmdb.google.com")),
    }
}

fn validate_kh(raw_url: &str, path: &str, query: &str) -> Result<()> {
    if path != "/flatfile" {
        return Err(reject(raw_url, "unsupported path on kh.google.com"));
    }

    let f1_body = query
        .strip_prefix("f1-")
        .ok_or_else(|| reject(raw_url, "kh.google.com flatfile query must start with f1-"))?;

    let (qt_path, epoch_str) = f1_body
        .split_once("-i.")
        .ok_or_else(|| reject(raw_url, "malformed default-layer f1 flatfile query"))?;
    validate_qt_path(raw_url, qt_path)?;
    validate_positive_u32(raw_url, epoch_str, "epoch")?;
    Ok(())
}

fn validate_qt_path(raw_url: &str, qt_path: &str) -> Result<()> {
    if qt_path.is_empty() || qt_path.len() > MAX_QT_PATH_LEN {
        return Err(reject(raw_url, "quadtree path length out of bounds"));
    }
    if !qt_path.starts_with('0') {
        return Err(reject(raw_url, "quadtree path must start with '0'"));
    }
    if !qt_path.bytes().all(|b| matches!(b, b'0'..=b'3')) {
        return Err(reject(
            raw_url,
            "quadtree path must contain only digits '0'-'3'",
        ));
    }
    Ok(())
}

fn validate_positive_u32(raw_url: &str, s: &str, field: &str) -> Result<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(reject(raw_url, &format!("invalid {field} digits")));
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(reject(
            raw_url,
            &format!("{field} must not have leading zeros"),
        ));
    }
    let val: u32 = s
        .parse()
        .map_err(|_| reject(raw_url, &format!("{field} out of u32 range")))?;
    if val == 0 {
        return Err(reject(
            raw_url,
            &format!("{field} must be greater than zero"),
        ));
    }
    Ok(val)
}

fn validate_packed_date_hex(raw_url: &str, s: &str) -> Result<u32> {
    if s.is_empty() || s.len() > 8 {
        return Err(reject(raw_url, "packed date hex length out of bounds"));
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(reject(raw_url, "packed date must be lowercase hex"));
    }
    let val = u32::from_str_radix(s, 16)
        .map_err(|_| reject(raw_url, "packed date hex out of u32 range"))?;
    if val == 0 {
        return Err(reject(raw_url, "packed date hex must be non-zero"));
    }
    Ok(val)
}

fn reject(url: &str, reason: &str) -> GehiError {
    GehiError::invalid_input(format!("URL blocked by allowlist ({reason}): {url}"))
        .with_hint("Only canonical HTTPS Google Earth Keyhole (khmdb.google.com, kh.google.com) and Esri World Imagery Wayback (s3-us-west-2.amazonaws.com, wayback.maptiles.arcgis.com, metadata.maptiles.arcgis.com) endpoints are permitted.")
}
