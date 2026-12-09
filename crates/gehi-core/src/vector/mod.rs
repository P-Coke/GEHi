pub mod gpkg;
pub mod kml;
pub mod reproject;
pub mod shp;

use crate::error::{GehiError, Result};
use crate::tile::Aoi;
use geo_types::Geometry;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use wkt::TryFromWkt;

/// A single vector feature normalized to WGS84 (`EPSG:4326`) with its identifier and attributes.
#[derive(Debug, Clone)]
pub struct VectorFeature {
    pub id: String,
    pub properties: BTreeMap<String, Value>,
    pub aoi: Aoi,
}

/// Reads vector features from `.geojson`, `.json`, `.wkt`, `.kml`, `.kmz`, `.shp`, or `.gpkg`,
/// auto-dispatching by file extension and normalizing coordinates to WGS84 (`EPSG:4326`).
pub fn read_features(path: &Path, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    match ext.as_deref() {
        Some("geojson" | "json") => {
            let content = std::fs::read_to_string(path).map_err(|e| {
                GehiError::io(format!(
                    "Failed to read GeoJSON file '{}': {e}",
                    path.display()
                ))
            })?;
            parse_geojson_features(&content, id_field)
        }
        Some("wkt") => {
            let content = std::fs::read_to_string(path).map_err(|e| {
                GehiError::io(format!("Failed to read WKT file '{}': {e}", path.display()))
            })?;
            parse_wkt_features(&content, id_field)
        }
        Some("kml") => kml::read_kml_features(path, id_field),
        Some("kmz") => kml::read_kmz_features(path, id_field),
        Some("shp") => shp::read_shp_features(path, id_field),
        Some("gpkg") => gpkg::read_gpkg_features(path, id_field),
        Some(other) => Err(GehiError::invalid_input(format!(
            "Unsupported vector file extension '.{other}' for '{}'",
            path.display()
        ))
        .with_hint("Supported vector formats: .geojson, .json, .wkt, .kml, .kmz, .shp, .gpkg.")),
        None => Err(GehiError::invalid_input(format!(
            "Vector file '{}' has no extension; cannot determine format",
            path.display()
        ))
        .with_hint(
            "Use one of the supported extensions: .geojson, .json, .wkt, .kml, .kmz, .shp, .gpkg.",
        )),
    }
}

/// Parses GeoJSON (`FeatureCollection`, `Feature`, or `Geometry`) into individual `VectorFeature`s.
pub fn parse_geojson_features(content: &str, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let gj: geojson::GeoJson = content
        .parse()
        .map_err(|e| GehiError::invalid_input(format!("Failed to parse GeoJSON: {e}")))?;

    let mut features = Vec::new();

    match gj {
        geojson::GeoJson::FeatureCollection(fc) => {
            for feat in fc.features {
                push_geojson_feature(feat, id_field, &mut features)?;
            }
        }
        geojson::GeoJson::Feature(feat) => {
            push_geojson_feature(feat, id_field, &mut features)?;
        }
        geojson::GeoJson::Geometry(geom_val) => {
            let geom = Geometry::<f64>::try_from(geom_val)
                .map_err(|e| GehiError::invalid_input(format!("Invalid GeoJSON geometry: {e}")))?;
            push_geometry_or_collection(geom, id_field, &mut features)?;
        }
    }

    if features.is_empty() {
        return Err(GehiError::invalid_input(
            "GeoJSON contains no features with valid geometries",
        ));
    }

    Ok(features)
}

/// Parses WKT text (single geometry, `GEOMETRYCOLLECTION`, or line-separated WKT) into `VectorFeature`s.
pub fn parse_wkt_features(content: &str, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(GehiError::invalid_input("WKT input is empty"));
    }

    let mut features = Vec::new();

    if let Ok(geom) = Geometry::<f64>::try_from_wkt_str(trimmed) {
        push_geometry_or_collection(geom, id_field, &mut features)?;
    } else {
        // Support newline-delimited WKT records.
        for (line_idx, raw_line) in trimmed.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let geom = Geometry::<f64>::try_from_wkt_str(line).map_err(|e| {
                GehiError::invalid_input(format!(
                    "Failed to parse WKT geometry on line {}: {e}",
                    line_idx + 1
                ))
            })?;
            push_geometry_or_collection(geom, id_field, &mut features)?;
        }
    }

    if features.is_empty() {
        return Err(GehiError::invalid_input(
            "WKT input contains no valid geometries",
        ));
    }

    Ok(features)
}

fn push_geojson_feature(
    feat: geojson::Feature,
    id_field: Option<&str>,
    out: &mut Vec<VectorFeature>,
) -> Result<()> {
    let Some(geom_val) = feat.geometry else {
        return Ok(());
    };
    let geom = Geometry::<f64>::try_from(geom_val)
        .map_err(|e| GehiError::invalid_input(format!("Invalid GeoJSON Feature geometry: {e}")))?;

    let mut properties = BTreeMap::new();
    if let Some(map) = feat.properties {
        for (k, v) in map {
            properties.insert(k, v);
        }
    }

    let explicit_id = feat.id.as_ref().and_then(|id| match id {
        geojson::feature::Id::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        geojson::feature::Id::Number(n) => Some(n.to_string()),
    });

    let aoi = Aoi::from_geometry(geom)?;
    let id = resolve_feature_id(id_field, explicit_id.as_deref(), &properties, out.len());
    out.push(VectorFeature {
        id,
        properties,
        aoi,
    });
    Ok(())
}

fn push_geometry_or_collection(
    geom: Geometry<f64>,
    id_field: Option<&str>,
    out: &mut Vec<VectorFeature>,
) -> Result<()> {
    match geom {
        Geometry::GeometryCollection(gc) => {
            for item in gc.0 {
                let aoi = Aoi::from_geometry(item)?;
                let properties = BTreeMap::new();
                let id = resolve_feature_id(id_field, None, &properties, out.len());
                out.push(VectorFeature {
                    id,
                    properties,
                    aoi,
                });
            }
        }
        other => {
            let aoi = Aoi::from_geometry(other)?;
            let properties = BTreeMap::new();
            let id = resolve_feature_id(id_field, None, &properties, out.len());
            out.push(VectorFeature {
                id,
                properties,
                aoi,
            });
        }
    }
    Ok(())
}

/// Resolves a deterministic feature identifier using the precedence:
/// `id_field` -> `explicit_id` -> `properties["id" | "fid" | "name" | "sample_id"]` -> `feature_{idx:04}`.
pub(crate) fn resolve_feature_id(
    id_field: Option<&str>,
    explicit_id: Option<&str>,
    properties: &BTreeMap<String, Value>,
    idx: usize,
) -> String {
    if let Some(field) = id_field
        && let Some(val) = lookup_property_as_id(properties, field)
    {
        return val;
    }

    if let Some(exp) = explicit_id {
        let trimmed = exp.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    for key in ["id", "fid", "name", "sample_id"] {
        if let Some(val) = lookup_property_as_id(properties, key) {
            return val;
        }
    }

    format!("feature_{idx:04}")
}

fn lookup_property_as_id(properties: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    if let Some(v) = properties.get(key)
        && let Some(s) = json_value_to_id_string(v)
    {
        return Some(s);
    }
    for (k, v) in properties {
        if k.eq_ignore_ascii_case(key)
            && let Some(s) = json_value_to_id_string(v)
        {
            return Some(s);
        }
    }
    None
}

fn json_value_to_id_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
