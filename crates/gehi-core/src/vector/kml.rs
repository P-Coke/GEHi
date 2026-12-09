use crate::error::{GehiError, Result};
use crate::tile::Aoi;
use crate::vector::{VectorFeature, resolve_feature_id};
use geo_types::{Coord, Geometry, LineString, MultiPolygon, Point, Polygon};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Maximum uncompressed KML size read from a `.kmz` archive (128 MiB).
const MAX_KMZ_KML_BYTES: u64 = 128 * 1024 * 1024;

/// Reads all `<Placemark>` features from a `.kml` file (native WGS84).
pub fn read_kml_features(path: &Path, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let xml = std::fs::read_to_string(path)
        .map_err(|e| GehiError::io(format!("Failed to read KML file '{}': {e}", path.display())))?;
    parse_kml_str(&xml, id_field)
}

/// Extracts the first `.kml` entry from a `.kmz` ZIP archive and parses its `<Placemark>` features.
pub fn read_kmz_features(path: &Path, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let file = File::open(path)
        .map_err(|e| GehiError::io(format!("Failed to open KMZ file '{}': {e}", path.display())))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        GehiError::invalid_input(format!(
            "Failed to open KMZ archive '{}': {e}",
            path.display()
        ))
    })?;

    // Prefer root `doc.kml`, otherwise fall back to the first `.kml` entry in the archive.
    let mut chosen_index: Option<usize> = None;
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).map_err(|e| {
            GehiError::invalid_input(format!("Failed to inspect KMZ entry {idx}: {e}"))
        })?;
        let name = entry.name();
        if name.eq_ignore_ascii_case("doc.kml") {
            chosen_index = Some(idx);
            break;
        }
        if chosen_index.is_none() && name.to_ascii_lowercase().ends_with(".kml") {
            chosen_index = Some(idx);
        }
    }

    let idx = chosen_index.ok_or_else(|| {
        GehiError::invalid_input(format!(
            "KMZ archive '{}' contains no .kml file",
            path.display()
        ))
    })?;

    let entry = archive.by_index(idx).map_err(|e| {
        GehiError::invalid_input(format!("Failed to extract KML entry from KMZ: {e}"))
    })?;
    if entry.size() > MAX_KMZ_KML_BYTES {
        return Err(GehiError::budget_exceeded(format!(
            "KMZ entry '{}' uncompressed size ({} bytes) exceeds limit ({MAX_KMZ_KML_BYTES} bytes)",
            entry.name(),
            entry.size()
        )));
    }

    let mut xml = String::new();
    entry
        .take(MAX_KMZ_KML_BYTES + 1)
        .read_to_string(&mut xml)
        .map_err(|e| {
            GehiError::invalid_input(format!(
                "Failed to read KML UTF-8 text from KMZ '{}': {e}",
                path.display()
            ))
        })?;
    if xml.len() as u64 > MAX_KMZ_KML_BYTES {
        return Err(GehiError::budget_exceeded(format!(
            "KMZ KML content exceeds limit ({MAX_KMZ_KML_BYTES} bytes)"
        )));
    }

    parse_kml_str(&xml, id_field)
}

#[derive(Default)]
struct PlacemarkBuilder {
    xml_id: Option<String>,
    name: Option<String>,
    properties: BTreeMap<String, Value>,
    polygons: Vec<Polygon<f64>>,
    other_geoms: Vec<Geometry<f64>>,
}

#[derive(Default)]
struct PolygonBuilder {
    outer: Option<LineString<f64>>,
    inners: Vec<LineString<f64>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundaryKind {
    Outer,
    Inner,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextTarget {
    None,
    Name,
    Description,
    Coordinates,
    DataValue,
    SimpleData,
}

/// Parses KML XML text into `Vec<VectorFeature>` (native EPSG:4326).
pub fn parse_kml_str(xml: &str, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut features = Vec::new();
    let mut placemark: Option<PlacemarkBuilder> = None;
    let mut current_polygon: Option<PolygonBuilder> = None;
    let mut boundary_kind: Option<BoundaryKind> = None;
    let mut in_point = false;
    let mut in_linestring = false;
    let mut current_data_key: Option<String> = None;
    let mut text_target = TextTarget::None;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                let tag = local_name_lower(e);
                match tag.as_str() {
                    "placemark" => {
                        let mut pm = PlacemarkBuilder::default();
                        if let Some(id_val) = extract_attr(e, b"id")
                            && !id_val.trim().is_empty()
                        {
                            pm.xml_id = Some(id_val.trim().to_string());
                        }
                        placemark = Some(pm);
                    }
                    "name" if placemark.is_some() && current_data_key.is_none() => {
                        text_buf.clear();
                        text_target = TextTarget::Name;
                    }
                    "description" if placemark.is_some() => {
                        text_buf.clear();
                        text_target = TextTarget::Description;
                    }
                    "data" if placemark.is_some() => {
                        current_data_key = extract_attr(e, b"name");
                    }
                    "value" if placemark.is_some() && current_data_key.is_some() => {
                        text_buf.clear();
                        text_target = TextTarget::DataValue;
                    }
                    "simpledata" if placemark.is_some() => {
                        current_data_key = extract_attr(e, b"name");
                        text_buf.clear();
                        text_target = TextTarget::SimpleData;
                    }
                    "polygon" if placemark.is_some() => {
                        current_polygon = Some(PolygonBuilder::default());
                    }
                    "outerboundaryis" if current_polygon.is_some() => {
                        boundary_kind = Some(BoundaryKind::Outer);
                    }
                    "innerboundaryis" if current_polygon.is_some() => {
                        boundary_kind = Some(BoundaryKind::Inner);
                    }
                    "point" if placemark.is_some() => {
                        in_point = true;
                    }
                    "linestring" if placemark.is_some() => {
                        in_linestring = true;
                    }
                    "coordinates" if placemark.is_some() => {
                        text_buf.clear();
                        text_target = TextTarget::Coordinates;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) => {
                if text_target != TextTarget::None {
                    let decoded = e.unescape().map_err(|err| {
                        GehiError::invalid_input(format!("Invalid XML text escape in KML: {err}"))
                    })?;
                    text_buf.push_str(&decoded);
                }
            }
            Ok(Event::CData(ref e)) => {
                if text_target != TextTarget::None {
                    let text = String::from_utf8_lossy(e.as_ref());
                    text_buf.push_str(&text);
                }
            }
            Ok(Event::End(ref e)) => {
                let tag = local_name_lower_end(e);
                match tag.as_str() {
                    "name" if text_target == TextTarget::Name => {
                        let val = text_buf.trim().to_string();
                        if let Some(pm) = placemark.as_mut()
                            && !val.is_empty()
                        {
                            pm.name = Some(val.clone());
                            pm.properties
                                .entry("name".to_string())
                                .or_insert(Value::String(val));
                        }
                        text_buf.clear();
                        text_target = TextTarget::None;
                    }
                    "description" if text_target == TextTarget::Description => {
                        let val = text_buf.trim().to_string();
                        if let Some(pm) = placemark.as_mut()
                            && !val.is_empty()
                        {
                            pm.properties
                                .entry("description".to_string())
                                .or_insert(Value::String(val));
                        }
                        text_buf.clear();
                        text_target = TextTarget::None;
                    }
                    "value" if text_target == TextTarget::DataValue => {
                        if let (Some(pm), Some(key)) =
                            (placemark.as_mut(), current_data_key.as_ref())
                        {
                            pm.properties
                                .insert(key.clone(), Value::String(text_buf.trim().to_string()));
                        }
                        text_buf.clear();
                        text_target = TextTarget::None;
                    }
                    "data" => {
                        current_data_key = None;
                    }
                    "simpledata" if text_target == TextTarget::SimpleData => {
                        if let (Some(pm), Some(key)) = (placemark.as_mut(), current_data_key.take())
                        {
                            pm.properties
                                .insert(key, Value::String(text_buf.trim().to_string()));
                        }
                        text_buf.clear();
                        text_target = TextTarget::None;
                    }
                    "coordinates" if text_target == TextTarget::Coordinates => {
                        let coords = parse_kml_coordinates(&text_buf)?;
                        if let Some(poly) = current_polygon.as_mut() {
                            if coords.len() >= 3 {
                                let ring = close_ring(coords);
                                match boundary_kind {
                                    Some(BoundaryKind::Inner) => poly.inners.push(ring),
                                    _ => poly.outer = Some(ring),
                                }
                            }
                        } else if in_point {
                            if let (Some(pm), Some(c)) = (placemark.as_mut(), coords.first()) {
                                pm.other_geoms.push(Geometry::Point(Point::from(*c)));
                            }
                        } else if in_linestring
                            && coords.len() >= 2
                            && let Some(pm) = placemark.as_mut()
                        {
                            pm.other_geoms
                                .push(Geometry::LineString(LineString::new(coords)));
                        }
                        text_buf.clear();
                        text_target = TextTarget::None;
                    }
                    "outerboundaryis" | "innerboundaryis" => {
                        boundary_kind = None;
                    }
                    "polygon" => {
                        if let (Some(pm), Some(poly_b)) =
                            (placemark.as_mut(), current_polygon.take())
                            && let Some(outer) = poly_b.outer
                        {
                            pm.polygons.push(Polygon::new(outer, poly_b.inners));
                        }
                    }
                    "point" => {
                        in_point = false;
                    }
                    "linestring" => {
                        in_linestring = false;
                    }
                    "placemark" => {
                        if let Some(pm) = placemark.take() {
                            let geom_opt = if pm.polygons.len() == 1 {
                                Some(Geometry::Polygon(pm.polygons.into_iter().next().unwrap()))
                            } else if pm.polygons.len() > 1 {
                                Some(Geometry::MultiPolygon(MultiPolygon::new(pm.polygons)))
                            } else if pm.other_geoms.len() == 1 {
                                pm.other_geoms.into_iter().next()
                            } else if pm.other_geoms.len() > 1 {
                                Some(Geometry::GeometryCollection(
                                    geo_types::GeometryCollection::new_from(pm.other_geoms),
                                ))
                            } else {
                                None
                            };

                            if let Some(geom) = geom_opt {
                                let aoi = Aoi::from_geometry(geom)?;
                                let explicit = pm.xml_id.as_deref().or(pm.name.as_deref());
                                let id = resolve_feature_id(
                                    id_field,
                                    explicit,
                                    &pm.properties,
                                    features.len(),
                                );
                                features.push(VectorFeature {
                                    id,
                                    properties: pm.properties,
                                    aoi,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(GehiError::invalid_input(format!(
                    "Failed to parse KML XML at position {}: {e}",
                    reader.error_position()
                )));
            }
            _ => {}
        }
    }

    if features.is_empty() {
        return Err(GehiError::invalid_input(
            "KML contains no Placemark features with valid geometries",
        ));
    }

    Ok(features)
}

fn local_name_lower(e: &BytesStart<'_>) -> String {
    let local = e.local_name();
    String::from_utf8_lossy(local.as_ref()).to_ascii_lowercase()
}

fn local_name_lower_end(e: &quick_xml::events::BytesEnd<'_>) -> String {
    let local = e.local_name();
    String::from_utf8_lossy(local.as_ref()).to_ascii_lowercase()
}

fn extract_attr(e: &BytesStart<'_>, attr_name: &[u8]) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr
            .key
            .local_name()
            .as_ref()
            .eq_ignore_ascii_case(attr_name)
        {
            return attr.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn parse_kml_coordinates(raw: &str) -> Result<Vec<Coord<f64>>> {
    let mut coords = Vec::new();
    for token in raw.split_whitespace() {
        let mut parts = token.split(',');
        let lon_str = parts.next().unwrap_or("").trim();
        let lat_str = parts.next().unwrap_or("").trim();
        if lon_str.is_empty() || lat_str.is_empty() {
            return Err(GehiError::invalid_input(format!(
                "Invalid KML coordinate tuple: '{token}'"
            )));
        }
        let lon: f64 = lon_str
            .parse()
            .map_err(|_| GehiError::invalid_input(format!("Invalid KML longitude '{lon_str}'")))?;
        let lat: f64 = lat_str
            .parse()
            .map_err(|_| GehiError::invalid_input(format!("Invalid KML latitude '{lat_str}'")))?;
        if !lon.is_finite() || !lat.is_finite() {
            return Err(GehiError::invalid_input(format!(
                "Non-finite KML coordinate ({lon}, {lat})"
            )));
        }
        coords.push(Coord { x: lon, y: lat });
    }
    Ok(coords)
}

fn close_ring(mut coords: Vec<Coord<f64>>) -> LineString<f64> {
    if let (Some(first), Some(last)) = (coords.first().copied(), coords.last().copied())
        && (first.x != last.x || first.y != last.y)
    {
        coords.push(first);
    }
    LineString::new(coords)
}
