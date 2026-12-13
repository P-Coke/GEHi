use crate::routes::{ApiError, ParsedDateSpec, parse_policy_opt};
use crate::state::{ServerState, TileSource};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gehi_core::{Result, XyzOutputFormat};
use serde::Deserialize;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// OGC WMTS 1.0.0 `ScaleDenominator` at zoom 0 for 256×256 Web Mercator tiles (`0.28 mm/px`).
pub const WMTS_SCALE_DENOM_256_Z0: f64 = 559_082_264.028_717_8;
/// OGC WMTS 1.0.0 `ScaleDenominator` at zoom 0 for 512×512 Web Mercator tiles (`0.28 mm/px`).
pub const WMTS_SCALE_DENOM_512_Z0: f64 = 279_541_132.014_358_9;
/// Web Mercator (`EPSG:3857`) top-left corner (`minX maxY`) in meters.
pub const WMTS_TOP_LEFT_3857: &str = "-20037508.342789244 20037508.342789244";
/// Maximum zoom level advertised in `WMTSCapabilities.xml` (`0..=21`).
pub const WMTS_MAX_ZOOM: u8 = 21;

#[derive(Debug, Default, Deserialize)]
pub struct WmtsQueryParams {
    pub policy: Option<String>,
    pub fallback: Option<u8>,
    pub max_diff: Option<u32>,
    pub lock_zoom: Option<u8>,
    pub zoom_offset: Option<i8>,
    pub default_fallback: Option<bool>,
    pub provider_inc: Option<String>,
    pub provider_exc: Option<String>,
    pub quality: Option<u8>,
    pub format: Option<String>,
}

/// `GET /wmts/{source}/{date}/WMTSCapabilities.xml`
///
/// Serves an OGC WMTS 1.0.0 RESTful capabilities document advertising both:
/// - `GoogleMapsCompatible512` (512×512 native 96 DPI tiles, cutting 1080p viewport requests ~4×), and
/// - `GoogleMapsCompatible` (standard 256×256 tiles for comparison/compatibility).
pub async fn get_wmts_capabilities(
    State(state): State<Arc<ServerState>>,
    Path((source_raw, date_raw)): Path<(String, String)>,
    Query(q): Query<WmtsQueryParams>,
) -> std::result::Result<Response, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let source = TileSource::parse_str(&source_raw)?;
    let date_spec = ParsedDateSpec::parse_str(&date_raw)?;
    let _policy = parse_policy_opt(q.policy.as_deref())?;
    let output_format = match q.format.as_deref() {
        Some(f) if !f.trim().is_empty() => XyzOutputFormat::parse_str(f)?,
        _ => XyzOutputFormat::Auto,
    };

    let xml = render_wmts_capabilities_xml(
        &state.bound_origin,
        source,
        &date_spec,
        output_format,
        &q,
        state.auth_token.as_deref(),
    )?;

    let mut resp = (StatusCode::OK, xml).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(resp)
}

/// Builds the complete OGC WMTS 1.0.0 XML capabilities document.
pub fn render_wmts_capabilities_xml(
    base_origin: &str,
    source: TileSource,
    date_spec: &ParsedDateSpec,
    output_format: XyzOutputFormat,
    params: &WmtsQueryParams,
    auth_token: Option<&str>,
) -> Result<String> {
    let source_str = source.as_str();
    let date_str = date_spec.cache_key();
    let ext = output_format.as_str();
    let mime = match output_format {
        XyzOutputFormat::Png => "image/png",
        XyzOutputFormat::Auto | XyzOutputFormat::Jpeg => "image/jpeg",
    };

    let base_trimmed = base_origin.trim_end_matches('/');
    let tpl_512 = build_tile_template_url(
        base_trimmed,
        source_str,
        &date_str,
        ext,
        512,
        params,
        auth_token,
    );
    let tpl_256 = build_tile_template_url(
        base_trimmed,
        source_str,
        &date_str,
        ext,
        256,
        params,
        auth_token,
    );

    let cap_url = format!("{base_trimmed}/wmts/{source_str}/{date_str}/WMTSCapabilities.xml");
    let cap_url_xml = xml_escape(&cap_url);
    let tpl_512_xml = xml_escape(&tpl_512);
    let tpl_256_xml = xml_escape(&tpl_256);
    let title_base = xml_escape(&format!("GEHi {source_str} ({date_str})"));

    let mut xml = String::with_capacity(16 * 1024);
    xml.push_str(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Capabilities xmlns="http://www.opengis.net/wmts/1.0"
              xmlns:ows="http://www.opengis.net/ows/1.1"
              xmlns:xlink="http://www.w3.org/1999/xlink"
              xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
              xsi:schemaLocation="http://www.opengis.net/wmts/1.0 http://schemas.opengis.net/wmts/1.0/wmtsGetCapabilities_response.xsd"
              version="1.0.0">
  <ows:ServiceIdentification>
    <ows:Title>GEHi Local Historical Imagery WMTS</ows:Title>
    <ows:Abstract>High-performance local WMTS 1.0.0 service for Google Earth Historical Imagery and Esri World Imagery Wayback.</ows:Abstract>
    <ows:ServiceType>OGC WMTS</ows:ServiceType>
    <ows:ServiceTypeVersion>1.0.0</ows:ServiceTypeVersion>
  </ows:ServiceIdentification>
  <ows:OperationsMetadata>
    <ows:Operation name="GetCapabilities">
      <ows:DCP>
        <ows:HTTP>
          <ows:Get xlink:href=""#,
    );
    xml.push_str(&cap_url_xml);
    xml.push_str(
        r#"">
            <ows:Constraint name="GetEncoding">
              <ows:AllowedValues>
                <ows:Value>RESTful</ows:Value>
              </ows:AllowedValues>
            </ows:Constraint>
          </ows:Get>
        </ows:HTTP>
      </ows:DCP>
    </ows:Operation>
  </ows:OperationsMetadata>
  <Contents>
"#,
    );

    // Layer 1 (default): 512px native 96 DPI layer using GoogleMapsCompatible512
    write_layer_xml(
        &mut xml,
        "gehi_512",
        &format!("{title_base} — 512px Fast (96 DPI)"),
        mime,
        "GoogleMapsCompatible512",
        &tpl_512_xml,
    );

    // Layer 2 (comparison/compatibility): standard 256px layer using GoogleMapsCompatible
    write_layer_xml(
        &mut xml,
        "gehi_256",
        &format!("{title_base} — 256px Standard"),
        mime,
        "GoogleMapsCompatible",
        &tpl_256_xml,
    );

    // TileMatrixSet 1: GoogleMapsCompatible512 (512x512, 96 DPI native scale)
    write_matrix_set_xml(
        &mut xml,
        "GoogleMapsCompatible512",
        "Web Mercator 512px (EPSG:3857)",
        512,
        WMTS_SCALE_DENOM_512_Z0,
        WMTS_MAX_ZOOM,
    );

    // TileMatrixSet 2: GoogleMapsCompatible (256x256 standard)
    write_matrix_set_xml(
        &mut xml,
        "GoogleMapsCompatible",
        "Web Mercator 256px (EPSG:3857)",
        256,
        WMTS_SCALE_DENOM_256_Z0,
        WMTS_MAX_ZOOM,
    );

    xml.push_str("  </Contents>\n</Capabilities>\n");
    Ok(xml)
}

fn write_layer_xml(
    out: &mut String,
    identifier: &str,
    title_escaped: &str,
    mime: &str,
    matrix_set_id: &str,
    template_xml: &str,
) {
    let _ = write!(
        out,
        r#"    <Layer>
      <ows:Title>{title_escaped}</ows:Title>
      <ows:Identifier>{identifier}</ows:Identifier>
      <ows:WGS84BoundingBox crs="urn:ogc:def:crs:OGC:2:84">
        <ows:LowerCorner>-180.0 -85.05112877980659</ows:LowerCorner>
        <ows:UpperCorner>180.0 85.05112877980659</ows:UpperCorner>
      </ows:WGS84BoundingBox>
      <Style isDefault="true">
        <ows:Identifier>default</ows:Identifier>
      </Style>
      <Format>{mime}</Format>
      <TileMatrixSetLink>
        <TileMatrixSet>{matrix_set_id}</TileMatrixSet>
      </TileMatrixSetLink>
      <ResourceURL format="{mime}" resourceType="tile" template="{template_xml}"/>
    </Layer>
"#
    );
}

fn write_matrix_set_xml(
    out: &mut String,
    identifier: &str,
    title: &str,
    tile_size: u32,
    scale_denom_z0: f64,
    max_zoom: u8,
) {
    let _ = write!(
        out,
        r#"    <TileMatrixSet>
      <ows:Title>{title}</ows:Title>
      <ows:Identifier>{identifier}</ows:Identifier>
      <ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>
"#
    );

    for z in 0..=max_zoom {
        let matrix_dim = 1u64 << z;
        let scale_denom = scale_denom_z0 / (matrix_dim as f64);
        let _ = write!(
            out,
            r#"      <TileMatrix>
        <ows:Identifier>{z}</ows:Identifier>
        <ScaleDenominator>{scale_denom}</ScaleDenominator>
        <TopLeftCorner>{WMTS_TOP_LEFT_3857}</TopLeftCorner>
        <TileWidth>{tile_size}</TileWidth>
        <TileHeight>{tile_size}</TileHeight>
        <MatrixWidth>{matrix_dim}</MatrixWidth>
        <MatrixHeight>{matrix_dim}</MatrixHeight>
      </TileMatrix>
"#
        );
    }

    out.push_str("    </TileMatrixSet>\n");
}

fn build_tile_template_url(
    base_origin: &str,
    source: &str,
    date: &str,
    ext: &str,
    tile_size: u32,
    q: &WmtsQueryParams,
    auth_token: Option<&str>,
) -> String {
    let mut qs_pairs: Vec<(String, String)> = Vec::with_capacity(11);
    qs_pairs.push(("tile_size".to_owned(), tile_size.to_string()));

    if let Some(ref v) = q.policy
        && !v.trim().is_empty()
    {
        qs_pairs.push(("policy".to_owned(), v.trim().to_owned()));
    }
    if let Some(v) = q.fallback {
        qs_pairs.push(("fallback".to_owned(), v.to_string()));
    }
    if let Some(v) = q.max_diff {
        qs_pairs.push(("max_diff".to_owned(), v.to_string()));
    }
    if let Some(v) = q.lock_zoom {
        qs_pairs.push(("lock_zoom".to_owned(), v.to_string()));
    }
    if let Some(v) = q.zoom_offset {
        qs_pairs.push(("zoom_offset".to_owned(), v.to_string()));
    }
    if let Some(v) = q.default_fallback {
        qs_pairs.push(("default_fallback".to_owned(), v.to_string()));
    }
    if let Some(ref v) = q.provider_inc
        && !v.trim().is_empty()
    {
        qs_pairs.push(("provider_inc".to_owned(), v.trim().to_owned()));
    }
    if let Some(ref v) = q.provider_exc
        && !v.trim().is_empty()
    {
        qs_pairs.push(("provider_exc".to_owned(), v.trim().to_owned()));
    }
    if let Some(v) = q.quality {
        qs_pairs.push(("quality".to_owned(), v.to_string()));
    }
    if let Some(tok) = auth_token
        && !tok.is_empty()
    {
        qs_pairs.push(("token".to_owned(), tok.to_owned()));
    }

    let mut url = format!(
        "{base_origin}/tiles/{source}/{date}/{{TileMatrix}}/{{TileCol}}/{{TileRow}}.{ext}?"
    );
    for (idx, (k, v)) in qs_pairs.iter().enumerate() {
        if idx > 0 {
            url.push('&');
        }
        url.push_str(k);
        url.push('=');
        url.push_str(&percent_encode_query_value(v));
    }
    url
}

fn percent_encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b',') {
            out.push(char::from(b));
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use quick_xml::Reader;
    use quick_xml::events::Event;

    #[test]
    fn wmts_capabilities_xml_valid_matrices_scales_and_escaping() {
        let params = WmtsQueryParams {
            policy: Some("on_or_before".to_owned()),
            fallback: Some(6),
            max_diff: Some(90),
            lock_zoom: Some(18),
            zoom_offset: Some(-1),
            default_fallback: Some(true),
            provider_inc: Some("Maxar & <Airbus>".to_owned()),
            provider_exc: Some("Landsat\"Test'".to_owned()),
            quality: Some(90),
            format: Some("auto".to_owned()),
        };
        let xml = render_wmts_capabilities_xml(
            "http://127.0.0.1:8765",
            TileSource::Google,
            &ParsedDateSpec::parse_str("2024-12-07").unwrap(),
            XyzOutputFormat::Auto,
            &params,
            Some("tok&1<2>\"3'"),
        )
        .unwrap();

        // 1. Parse strictly with quick-xml to guarantee 100% well-formed XML
        let mut reader = Reader::from_str(&xml);
        let mut buf = Vec::new();
        let mut resource_templates: Vec<String> = Vec::new();
        let mut matrix_count = 0usize;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) if e.name().as_ref() == b"ResourceURL" => {
                    for attr in e.attributes() {
                        let attr = attr.expect("valid XML attribute");
                        if attr.key.as_ref() == b"template" {
                            let decoded = attr.unescape_value().unwrap().into_owned();
                            resource_templates.push(decoded);
                        }
                    }
                }
                Ok(Event::Start(e)) if e.name().as_ref() == b"TileMatrix" => {
                    matrix_count += 1;
                }
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(err) => panic!("WMTSCapabilities.xml failed strict XML parse: {err}"),
            }
            buf.clear();
        }

        // 22 zoom levels (0..=21) * 2 TileMatrixSets = 44 TileMatrix nodes
        assert_eq!(matrix_count, 44);
        assert_eq!(resource_templates.len(), 2);

        // Raw XML must strictly escape '&' as '&amp;' (no bare '&' in attributes)
        assert!(xml.contains("&amp;policy=on_or_before"));
        assert!(xml.contains("&amp;token=tok%261%3C2%3E%223%27"));
        assert!(!xml.contains("Maxar & <Airbus>"));

        // Decoded templates carry tile_size=512 (layer 1) and tile_size=256 (layer 2) + all forwarded params
        let t512 = &resource_templates[0];
        let t256 = &resource_templates[1];
        assert!(t512.starts_with(
            "http://127.0.0.1:8765/tiles/google/2024-12-07/{TileMatrix}/{TileCol}/{TileRow}.auto?tile_size=512"
        ));
        assert!(t256.starts_with(
            "http://127.0.0.1:8765/tiles/google/2024-12-07/{TileMatrix}/{TileCol}/{TileRow}.auto?tile_size=256"
        ));
        for expected in [
            "policy=on_or_before",
            "fallback=6",
            "max_diff=90",
            "lock_zoom=18",
            "zoom_offset=-1",
            "default_fallback=true",
            "provider_inc=Maxar%20%26%20%3CAirbus%3E",
            "provider_exc=Landsat%22Test%27",
            "quality=90",
            "token=tok%261%3C2%3E%223%27",
        ] {
            assert!(t512.contains(expected), "missing {expected} in {t512}");
            assert!(t256.contains(expected), "missing {expected} in {t256}");
        }

        // Verify exact ScaleDenominator values at z=0 and z=1 for both 512px and 256px sets
        assert!(xml.contains("<ScaleDenominator>279541132.0143589</ScaleDenominator>"));
        assert!(xml.contains("<ScaleDenominator>139770566.00717944</ScaleDenominator>"));
        assert!(xml.contains("<ScaleDenominator>559082264.0287178</ScaleDenominator>"));
        assert!(
            xml.contains("<TopLeftCorner>-20037508.342789244 20037508.342789244</TopLeftCorner>")
        );
        assert!(xml.contains("<ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>"));
    }
}
