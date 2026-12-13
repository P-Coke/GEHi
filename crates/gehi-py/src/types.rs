use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gehi_core::provider::ImagerySource as ProviderSource;
use gehi_core::vector::{
    VectorFeature, parse_geojson_features, read_features as core_read_features,
};
use gehi_core::{
    Aoi, BBox, BatchDownloadTask, BigTiffMode, CacheClearScope, CacheMode, Compression,
    DateMatchPolicy, DatedTileRecord, FeatureSelectionRule, FeatureSpec, FetchedTile,
    GehiError as CoreGehiError, KeyholeTile, PackedDate, ProgressCallback, ProgressEvent,
    QuadtreePacket, RasterBuffer, RenderedXyzTile, ResampleMode, SelectionRule, TILE_SIZE,
    TilePlan, WindowPick,
};
use numpy::ndarray::Array3;
use numpy::{IntoPyArray, PyArray3};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use serde::Serialize;

use crate::errors::to_py_err;

// ---------------------------------------------------------------------------
// Pack Format
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackFormat {
    Tif,
    Gpkg,
    Mbtiles,
}

pub fn parse_pack_format(py: Python<'_>, s: &str) -> PyResult<PackFormat> {
    match s.trim().to_ascii_lowercase().as_str() {
        "tif" | "tiff" | "geotiff" => Ok(PackFormat::Tif),
        "gpkg" | "geopackage" => Ok(PackFormat::Gpkg),
        "mbtiles" => Ok(PackFormat::Mbtiles),
        other => Err(to_py_err(
            py,
            CoreGehiError::invalid_input(format!(
                "Unknown pack format '{other}'; expected one of: 'tif', 'gpkg', 'mbtiles'"
            )),
        )),
    }
}

pub fn parse_source(py: Python<'_>, s: &str) -> PyResult<ProviderSource> {
    s.parse::<ProviderSource>().map_err(|e| to_py_err(py, e))
}

// ---------------------------------------------------------------------------
// serde_json::Value <-> Python Conversions
// ---------------------------------------------------------------------------

pub fn json_value_to_py<'py>(
    py: Python<'py>,
    val: &serde_json::Value,
) -> PyResult<Bound<'py, PyAny>> {
    match val {
        serde_json::Value::Null => Ok(py.None().into_bound(py)),
        serde_json::Value::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any())
            } else if let Some(u) = n.as_u64() {
                Ok(u.into_pyobject(py)?.into_any())
            } else if let Some(f) = n.as_f64() {
                Ok(f.into_pyobject(py)?.into_any())
            } else {
                Ok(py.None().into_bound(py))
            }
        }
        serde_json::Value::String(s) => Ok(PyString::new(py, s).into_any()),
        serde_json::Value::Array(items) => {
            let mut converted = Vec::with_capacity(items.len());
            for item in items {
                converted.push(json_value_to_py(py, item)?);
            }
            Ok(PyList::new(py, converted)?.into_any())
        }
        serde_json::Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_value_to_py(py, v)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

pub fn to_py_via_serde<'py, T: Serialize>(
    py: Python<'py>,
    value: &T,
) -> PyResult<Bound<'py, PyAny>> {
    let json = serde_json::to_value(value).map_err(|e| {
        to_py_err(
            py,
            CoreGehiError::protocol(format!("Failed to serialize result to Python object: {e}")),
        )
    })?;
    json_value_to_py(py, &json)
}

pub fn py_to_json_value(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<serde_json::Value> {
    if obj.is_none() {
        return Ok(serde_json::Value::Null);
    }
    // Check PyBool before PyInt because bool subclasses int in Python.
    if obj.is_instance_of::<PyBool>() {
        let b: bool = obj.extract()?;
        return Ok(serde_json::Value::Bool(b));
    }
    if obj.is_instance_of::<PyInt>() {
        if let Ok(i) = obj.extract::<i64>() {
            return Ok(serde_json::Value::Number(i.into()));
        }
        if let Ok(u) = obj.extract::<u64>() {
            return Ok(serde_json::Value::Number(u.into()));
        }
        let f: f64 = obj.extract()?;
        let n = serde_json::Number::from_f64(f).ok_or_else(|| {
            to_py_err(py, CoreGehiError::invalid_input("Non-finite integer value"))
        })?;
        return Ok(serde_json::Value::Number(n));
    }
    if obj.is_instance_of::<PyFloat>() {
        let f: f64 = obj.extract()?;
        let n = serde_json::Number::from_f64(f).ok_or_else(|| {
            to_py_err(
                py,
                CoreGehiError::invalid_input("Non-finite float value (NaN or Inf) is not allowed"),
            )
        })?;
        return Ok(serde_json::Value::Number(n));
    }
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(serde_json::Value::String(s.to_cow()?.into_owned()));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut map = serde_json::Map::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            let key = if let Ok(ks) = k.cast::<PyString>() {
                ks.to_cow()?.into_owned()
            } else {
                k.str()?.to_cow()?.into_owned()
            };
            map.insert(key, py_to_json_value(py, &v)?);
        }
        return Ok(serde_json::Value::Object(map));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let mut arr = Vec::with_capacity(list.len());
        for item in list.iter() {
            arr.push(py_to_json_value(py, &item)?);
        }
        return Ok(serde_json::Value::Array(arr));
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let mut arr = Vec::with_capacity(tuple.len());
        for item in tuple.iter() {
            arr.push(py_to_json_value(py, &item)?);
        }
        return Ok(serde_json::Value::Array(arr));
    }

    // Fallback: try numeric extraction (e.g. numpy scalar).
    if let Ok(i) = obj.extract::<i64>() {
        return Ok(serde_json::Value::Number(i.into()));
    }
    if let Ok(f) = obj.extract::<f64>()
        && let Some(n) = serde_json::Number::from_f64(f)
    {
        return Ok(serde_json::Value::Number(n));
    }

    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(format!(
            "Unsupported value type '{}' in structured input",
            obj.get_type().name()?
        )),
    ))
}

// ---------------------------------------------------------------------------
// AOI, Vector Feature, Date, and Enum Parsers
// ---------------------------------------------------------------------------

fn is_vector_file_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("geojson" | "json" | "wkt" | "kml" | "kmz" | "shp" | "gpkg")
    )
}

fn aoi_from_vector_file(py: Python<'_>, path: &Path) -> PyResult<Aoi> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("kml" | "kmz" | "shp" | "gpkg") => {
            let feats = core_read_features(path, None).map_err(|e| to_py_err(py, e))?;
            if feats.len() == 1 {
                return Ok(feats.into_iter().next().unwrap().aoi);
            }
            let mut geoms = Vec::with_capacity(feats.len());
            for f in feats {
                match f.aoi {
                    Aoi::Geometry { geom, .. } => geoms.push(geom),
                    Aoi::BBox(b) => {
                        let poly = geo_types::Polygon::new(
                            geo_types::LineString::from(vec![
                                (b.west, b.south),
                                (b.east, b.south),
                                (b.east, b.north),
                                (b.west, b.north),
                                (b.west, b.south),
                            ]),
                            vec![],
                        );
                        geoms.push(geo_types::Geometry::Polygon(poly));
                    }
                }
            }
            Aoi::from_geometry(geo_types::Geometry::GeometryCollection(
                geo_types::GeometryCollection(geoms),
            ))
            .map_err(|e| to_py_err(py, e))
        }
        _ => Aoi::from_file(path).map_err(|e| to_py_err(py, e)),
    }
}

/// Parses any supported Python AOI input:
/// - `(west, south, east, north)` tuple or list
/// - GeoJSON `dict`
/// - GeoJSON `str` (`{...}`)
/// - WKT `str` (`POLYGON((...))`, etc.)
/// - `"west,south,east,north"` bbox `str`
/// - `pathlib.Path` / `os.PathLike` or file path `str` (`.geojson`/`.wkt`/`.kml`/`.kmz`/`.shp`/`.gpkg`)
/// - Any object implementing `__geo_interface__` (Shapely, GeoPandas, etc.)
pub fn parse_aoi(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Aoi> {
    if obj.is_none() {
        return Err(to_py_err(
            py,
            CoreGehiError::invalid_input("AOI cannot be None"),
        ));
    }

    // 1. __geo_interface__ (Shapely, GeoPandas, custom geo objects)
    if obj.hasattr("__geo_interface__")? {
        let iface = obj.getattr("__geo_interface__")?;
        let val = py_to_json_value(py, &iface)?;
        let gj_str = serde_json::to_string(&val).map_err(|e| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(format!("Invalid __geo_interface__ payload: {e}")),
            )
        })?;
        return Aoi::from_geojson_str(&gj_str).map_err(|e| to_py_err(py, e));
    }

    // 2. GeoJSON dict
    if obj.is_instance_of::<PyDict>() {
        let val = py_to_json_value(py, obj)?;
        let gj_str = serde_json::to_string(&val).map_err(|e| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(format!("Invalid GeoJSON dict: {e}")),
            )
        })?;
        return Aoi::from_geojson_str(&gj_str).map_err(|e| to_py_err(py, e));
    }

    // 3. pathlib.Path / os.PathLike
    if obj.hasattr("__fspath__")? {
        let path: PathBuf = obj.extract()?;
        return aoi_from_vector_file(py, &path);
    }

    // 4. String: GeoJSON, file path, comma-separated bbox, or WKT
    if let Ok(s) = obj.cast::<PyString>() {
        let raw = s.to_cow()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("AOI string cannot be empty"),
            ));
        }
        if trimmed.starts_with('{') {
            return Aoi::from_geojson_str(trimmed).map_err(|e| to_py_err(py, e));
        }
        let path = Path::new(trimmed);
        if path.is_file() || is_vector_file_ext(path) {
            return aoi_from_vector_file(py, path);
        }
        // Check for "west,south,east,north" bbox string (no parentheses like WKT).
        if !trimmed.contains('(') && trimmed.matches(',').count() == 3 {
            let bbox = BBox::parse_str(trimmed).map_err(|e| to_py_err(py, e))?;
            return Ok(Aoi::from_bbox(bbox));
        }
        return Aoi::from_wkt_str(trimmed).map_err(|e| to_py_err(py, e));
    }

    // 5. (west, south, east, north) tuple, list, or 4-element sequence
    if obj.is_instance_of::<PyTuple>() || obj.is_instance_of::<PyList>() {
        let coords: Vec<f64> = obj.extract().map_err(|_| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "BBox tuple/list must contain exactly 4 finite numbers (west, south, east, north)",
                ),
            )
        })?;
        if coords.len() != 4 {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(format!(
                    "BBox tuple/list must have length 4 (west, south, east, north), got {}",
                    coords.len()
                )),
            ));
        }
        let bbox =
            BBox::new(coords[0], coords[1], coords[2], coords[3]).map_err(|e| to_py_err(py, e))?;
        return Ok(Aoi::from_bbox(bbox));
    }

    if let Ok((w, s, e, n)) = obj.extract::<(f64, f64, f64, f64)>() {
        let bbox = BBox::new(w, s, e, n).map_err(|err| to_py_err(py, err))?;
        return Ok(Aoi::from_bbox(bbox));
    }

    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(
            "Unsupported AOI type; expected (west, south, east, north) tuple/list, GeoJSON dict/str, WKT str, file path, or object with __geo_interface__",
        ),
    ))
}

pub fn aoi_to_geojson_value(aoi: &Aoi) -> serde_json::Value {
    match aoi {
        Aoi::BBox(b) => serde_json::json!({
            "type": "Polygon",
            "coordinates": [[
                [b.west, b.south],
                [b.east, b.south],
                [b.east, b.north],
                [b.west, b.north],
                [b.west, b.south]
            ]]
        }),
        Aoi::Geometry { geom, bbox } => {
            let gj = geojson::Geometry::from(geom);
            serde_json::to_value(gj).unwrap_or_else(|_| {
                serde_json::json!({
                    "type": "Polygon",
                    "coordinates": [[
                        [bbox.west, bbox.south],
                        [bbox.east, bbox.south],
                        [bbox.east, bbox.north],
                        [bbox.west, bbox.north],
                        [bbox.west, bbox.south]
                    ]]
                })
            })
        }
    }
}

pub fn vector_feature_to_py<'py>(
    py: Python<'py>,
    feat: &VectorFeature,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("id", &feat.id)?;
    let props = PyDict::new(py);
    for (k, v) in &feat.properties {
        props.set_item(k, json_value_to_py(py, v)?)?;
    }
    d.set_item("properties", props)?;
    d.set_item("bounds", bbox_to_py(py, feat.aoi.bounds())?)?;
    d.set_item(
        "geometry",
        json_value_to_py(py, &aoi_to_geojson_value(&feat.aoi))?,
    )?;
    Ok(d)
}

/// Parses a vector file path, GeoJSON FeatureCollection dict, or iterable of feature dicts
/// (matching `read_features` / `features_from_geodataframe` / `{"id": ..., "aoi": ...}`)
/// into `Vec<FeatureSpec>`.
pub fn parse_feature_specs(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    id_field: Option<&str>,
) -> PyResult<Vec<FeatureSpec>> {
    if obj.is_none() {
        return Err(to_py_err(
            py,
            CoreGehiError::invalid_input("features cannot be None"),
        ));
    }

    // 1. PathLike or file path string
    if obj.hasattr("__fspath__")? {
        let path: PathBuf = obj.extract()?;
        let feats = core_read_features(&path, id_field).map_err(|e| to_py_err(py, e))?;
        return Ok(feats
            .into_iter()
            .map(|f| FeatureSpec {
                id: f.id,
                aoi: f.aoi,
                properties: f.properties,
            })
            .collect());
    }
    if let Ok(s) = obj.cast::<PyString>() {
        let raw = s.to_cow()?;
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            let feats = parse_geojson_features(trimmed, id_field).map_err(|e| to_py_err(py, e))?;
            return Ok(feats
                .into_iter()
                .map(|f| FeatureSpec {
                    id: f.id,
                    aoi: f.aoi,
                    properties: f.properties,
                })
                .collect());
        }
        let path = Path::new(trimmed);
        let feats = core_read_features(path, id_field).map_err(|e| to_py_err(py, e))?;
        return Ok(feats
            .into_iter()
            .map(|f| FeatureSpec {
                id: f.id,
                aoi: f.aoi,
                properties: f.properties,
            })
            .collect());
    }

    // 2. GeoJSON FeatureCollection / Feature dict
    if let Ok(dict) = obj.cast::<PyDict>()
        && let Some(t) = dict.get_item("type")?
        && let Ok(ts) = t.extract::<String>()
        && (ts == "FeatureCollection" || ts == "Feature")
    {
        let val = py_to_json_value(py, obj)?;
        let gj_str = serde_json::to_string(&val).map_err(|e| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(format!("Invalid GeoJSON features dict: {e}")),
            )
        })?;
        let feats = parse_geojson_features(&gj_str, id_field).map_err(|e| to_py_err(py, e))?;
        return Ok(feats
            .into_iter()
            .map(|f| FeatureSpec {
                id: f.id,
                aoi: f.aoi,
                properties: f.properties,
            })
            .collect());
    }

    // 3. Iterable of feature dicts
    let mut specs = Vec::new();
    for (idx, item_res) in obj.try_iter()?.enumerate() {
        let item = item_res?;
        let dict = item.cast::<PyDict>().map_err(|_| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(format!(
                    "Feature at index {idx} must be a dict with 'aoi' or 'geometry'"
                )),
            )
        })?;

        let mut properties: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        if let Some(p_obj) = dict.get_item("properties")?
            && !p_obj.is_none()
            && let Ok(p_dict) = p_obj.cast::<PyDict>()
        {
            for (k, v) in p_dict.iter() {
                let key = k.str()?.to_cow()?.into_owned();
                properties.insert(key, py_to_json_value(py, &v)?);
            }
        }

        let explicit_id: Option<String> = match dict.get_item("id")? {
            Some(v) if !v.is_none() => Some(v.str()?.to_cow()?.into_owned()),
            _ => None,
        };
        let id = if let Some(field) = id_field
            && let Some(val) = properties.get(field)
        {
            match val {
                serde_json::Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => explicit_id.unwrap_or_else(|| format!("feature_{idx:04}")),
            }
        } else if let Some(eid) = explicit_id {
            eid
        } else {
            format!("feature_{idx:04}")
        };

        let aoi = if let Some(aoi_obj) = dict.get_item("aoi")?
            && !aoi_obj.is_none()
        {
            parse_aoi(py, &aoi_obj)?
        } else if let Some(geom_obj) = dict.get_item("geometry")?
            && !geom_obj.is_none()
        {
            parse_aoi(py, &geom_obj)?
        } else {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(format!(
                    "Feature '{id}' at index {idx} is missing required 'aoi' or 'geometry' key"
                )),
            ));
        };

        specs.push(FeatureSpec {
            id,
            aoi,
            properties,
        });
    }

    Ok(specs)
}

fn parse_window_pick(py: Python<'_>, obj: Option<&Bound<'_, PyAny>>) -> PyResult<WindowPick> {
    let Some(val) = obj else {
        return Ok(WindowPick::BestCoverage);
    };
    if val.is_none() {
        return Ok(WindowPick::BestCoverage);
    }
    if let Ok(s) = val.cast::<PyString>() {
        let cow = s.to_cow()?;
        let norm = cow.trim().to_ascii_lowercase().replace('-', "_");
        if let Some(rest) = norm.strip_prefix("closest_to:") {
            let d = PackedDate::parse_iso(rest.trim()).map_err(|e| to_py_err(py, e))?;
            return Ok(WindowPick::ClosestTo(d));
        }
        return match norm.as_str() {
            "best_coverage" | "best" => Ok(WindowPick::BestCoverage),
            "latest" | "newest" => Ok(WindowPick::Latest),
            "all" => Ok(WindowPick::All),
            other => Err(to_py_err(
                py,
                CoreGehiError::invalid_input(format!(
                    "Unknown WindowPick '{other}'; expected 'best_coverage', 'latest', 'all', or {{'closest_to': 'YYYY-MM-DD'}}"
                )),
            )),
        };
    }
    if let Ok(d) = val.cast::<PyDict>()
        && let Some(target) = d.get_item("closest_to")?
    {
        let dt = parse_date(py, &target)?;
        return Ok(WindowPick::ClosestTo(dt));
    }
    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(
            "Invalid 'pick' value; expected 'best_coverage', 'latest', 'all', or {'closest_to': 'YYYY-MM-DD'}",
        ),
    ))
}

fn parse_month_day(py: Python<'_>, obj: Option<&Bound<'_, PyAny>>) -> PyResult<Option<(u8, u8)>> {
    let Some(val) = obj else {
        return Ok(None);
    };
    if val.is_none() {
        return Ok(None);
    }
    if let Ok((m, d)) = val.extract::<(u8, u8)>() {
        if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(format!(
                    "Invalid (month, day) tuple ({m}, {d}); month must be 1..=12 and day 1..=31"
                )),
            ));
        }
        return Ok(Some((m, d)));
    }
    if let Ok(s) = val.cast::<PyString>() {
        let cow = s.to_cow()?;
        let parts: Vec<&str> = cow.trim().split('-').collect();
        if parts.len() == 2
            && let (Ok(m), Ok(d)) = (parts[0].parse::<u8>(), parts[1].parse::<u8>())
            && (1..=12).contains(&m)
            && (1..=31).contains(&d)
        {
            return Ok(Some((m, d)));
        }
    }
    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(
            "season_from/season_to must be a (month, day) tuple or 'MM-DD' string",
        ),
    ))
}

fn parse_single_rule_dict(py: Python<'_>, dict: &Bound<'_, PyDict>) -> PyResult<SelectionRule> {
    let kind: String = dict
        .get_item("kind")?
        .ok_or_else(|| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "Selection rule dict missing 'kind' ('exact_dates', 'date_window', 'yearly', or 'latest_n')",
                ),
            )
        })?
        .extract()?;

    match kind.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "exact_dates" | "exact" => {
            let dates_obj = dict.get_item("dates")?.ok_or_else(|| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input("exact_dates rule missing 'dates' list"),
                )
            })?;
            let mut dates = Vec::new();
            for item in dates_obj.try_iter()? {
                dates.push(parse_date(py, &item?)?);
            }
            Ok(SelectionRule::ExactDates(dates))
        }
        "date_window" | "window" => {
            let from_obj = dict
                .get_item("from")?
                .or(dict.get_item("date_from")?)
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input("date_window rule missing 'from'"),
                    )
                })?;
            let to_obj = dict
                .get_item("to")?
                .or(dict.get_item("date_to")?)
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input("date_window rule missing 'to'"),
                    )
                })?;
            let from = parse_date(py, &from_obj)?;
            let to = parse_date(py, &to_obj)?;
            let pick_obj = dict.get_item("pick")?;
            let pick = parse_window_pick(py, pick_obj.as_ref())?;
            let min_coverage: f64 = match dict.get_item("min_coverage")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => 0.0,
            };
            Ok(SelectionRule::DateWindow {
                from,
                to,
                pick,
                min_coverage,
            })
        }
        "yearly" => {
            let from_year: u16 = dict
                .get_item("from_year")?
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input("yearly rule missing 'from_year'"),
                    )
                })?
                .extract()?;
            let to_year: u16 = dict
                .get_item("to_year")?
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input("yearly rule missing 'to_year'"),
                    )
                })?
                .extract()?;
            let sf_obj = dict.get_item("season_from")?;
            let st_obj = dict.get_item("season_to")?;
            let season_from = parse_month_day(py, sf_obj.as_ref())?;
            let season_to = parse_month_day(py, st_obj.as_ref())?;
            let pick_obj = dict.get_item("pick")?;
            let pick = parse_window_pick(py, pick_obj.as_ref())?;
            let min_coverage: f64 = match dict.get_item("min_coverage")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => 0.0,
            };
            Ok(SelectionRule::Yearly {
                from_year,
                to_year,
                season_from,
                season_to,
                pick,
                min_coverage,
            })
        }
        "latest_n" | "latest" => {
            let n: usize = dict
                .get_item("n")?
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input("latest_n rule missing 'n'"),
                    )
                })?
                .extract()?;
            let min_coverage: f64 = match dict.get_item("min_coverage")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => 0.0,
            };
            Ok(SelectionRule::LatestN { n, min_coverage })
        }
        other => Err(to_py_err(
            py,
            CoreGehiError::invalid_input(format!(
                "Unknown selection rule kind '{other}'; expected 'exact_dates', 'date_window', 'yearly', or 'latest_n'"
            )),
        )),
    }
}

pub fn parse_selection_rules(
    py: Python<'_>,
    rules_obj: &Bound<'_, PyAny>,
) -> PyResult<Vec<FeatureSelectionRule>> {
    let mut out = Vec::new();
    for (idx, item_res) in rules_obj.try_iter()?.enumerate() {
        let item = item_res?;
        let dict = item.cast::<PyDict>().map_err(|_| {
            to_py_err(
                py,
                CoreGehiError::invalid_input(format!(
                    "Selection rule at index {idx} must be a dict"
                )),
            )
        })?;
        let feature_id: Option<String> = match dict.get_item("feature_id")? {
            Some(v) if !v.is_none() => Some(v.extract()?),
            _ => None,
        };
        let rule = if let Some(inner) = dict.get_item("rule")?
            && !inner.is_none()
        {
            let inner_dict = inner.cast::<PyDict>().map_err(|_| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(format!(
                        "Selection rule 'rule' field at index {idx} must be a dict"
                    )),
                )
            })?;
            parse_single_rule_dict(py, inner_dict)?
        } else {
            parse_single_rule_dict(py, dict)?
        };
        out.push(FeatureSelectionRule { feature_id, rule });
    }
    Ok(out)
}

pub fn batch_task_to_py<'py>(
    py: Python<'py>,
    task: &BatchDownloadTask,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("id", &task.id)?;
    d.set_item("source", task.source.as_str())?;
    d.set_item(
        "aoi",
        json_value_to_py(py, &aoi_to_geojson_value(&task.aoi))?,
    )?;
    d.set_item("zoom", task.zoom)?;
    d.set_item("out_path", task.out_path.to_string_lossy().as_ref())?;
    match task.options.target_date {
        Some(dt) => d.set_item("date", dt.to_iso())?,
        None => d.set_item("date", py.None())?,
    }
    let policy_str = match task.options.match_policy {
        DateMatchPolicy::Exact => "exact",
        DateMatchPolicy::OnOrBefore => "on_or_before",
        DateMatchPolicy::Closest => "closest",
        DateMatchPolicy::OnOrAfter => "on_or_after",
    };
    d.set_item("match_policy", policy_str)?;
    d.set_item("fallback_levels", task.options.fallback_levels)?;
    let (comp_str, jpeg_q) = if task.options.jpeg_passthrough {
        ("jpeg_passthrough", 92u8)
    } else {
        match task.options.compression {
            Compression::Deflate => ("deflate", 85u8),
            Compression::Zstd => ("zstd", 85u8),
            Compression::Lzw => ("lzw", 85u8),
            Compression::Jpeg { quality } => ("jpeg", quality),
            Compression::None => ("none", 85u8),
        }
    };
    d.set_item("compression", comp_str)?;
    d.set_item("jpeg_quality", jpeg_q)?;
    d.set_item("alpha", task.options.alpha)?;
    d.set_item("clip_aoi", task.options.clip_to_aoi)?;
    d.set_item("overwrite", task.options.overwrite)?;
    d.set_item("world_file", task.options.world_file)?;
    d.set_item("target_crs", &task.options.target_crs)?;
    d.set_item("max_tiles", task.options.max_tiles)?;
    d.set_item("max_date_diff_days", task.options.max_date_diff_days)?;
    d.set_item("force_no_limit", task.options.force_no_limit)?;
    if let Some(b) = task.options.max_raster_bytes {
        d.set_item("max_raster_mb", b.div_ceil(1024 * 1024))?;
    }
    Ok(d)
}

pub fn validate_template_safety(py: Python<'_>, template: &str) -> PyResult<()> {
    gehi_core::fs_util::validate_relative_template(template).map_err(|e| to_py_err(py, e))
}

/// Parses a required date from ISO `YYYY-MM-DD` string, `datetime.date`, or raw packed `int`.
pub fn parse_date(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<PackedDate> {
    if obj.is_none() {
        return Err(to_py_err(
            py,
            CoreGehiError::invalid_input("Date cannot be None for this operation"),
        ));
    }
    if let Ok(s) = obj.cast::<PyString>() {
        let cow = s.to_cow()?;
        return PackedDate::parse_iso(&cow).map_err(|e| to_py_err(py, e));
    }
    if !obj.is_instance_of::<PyBool>() && obj.is_instance_of::<PyInt>() {
        let raw: u32 = obj.extract().map_err(|_| {
            to_py_err(
                py,
                CoreGehiError::invalid_input("Packed date integer must be a positive u32"),
            )
        })?;
        return PackedDate::from_packed(raw).map_err(|e| to_py_err(py, e));
    }
    // Support Python datetime.date / datetime.datetime objects
    if obj.hasattr("year")? && obj.hasattr("month")? && obj.hasattr("day")? {
        let year: i32 = obj.getattr("year")?.extract()?;
        let month: u32 = obj.getattr("month")?.extract()?;
        let day: u32 = obj.getattr("day")?.extract()?;
        return PackedDate::from_ymd(year, month, day).map_err(|e| to_py_err(py, e));
    }

    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(
            "Invalid date argument; expected ISO 'YYYY-MM-DD' string, datetime.date, or packed date int",
        ),
    ))
}

/// Parses an optional date (`None` or `"latest"` resolves to `Ok(None)`).
pub fn parse_optional_date(
    py: Python<'_>,
    obj: Option<&Bound<'_, PyAny>>,
) -> PyResult<Option<PackedDate>> {
    let Some(val) = obj else {
        return Ok(None);
    };
    if val.is_none() {
        return Ok(None);
    }
    if let Ok(s) = val.cast::<PyString>() {
        let cow = s.to_cow()?;
        let trimmed = cow.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
            return Ok(None);
        }
    }
    parse_date(py, val).map(Some)
}

pub fn parse_cache_mode(py: Python<'_>, s: &str) -> PyResult<CacheMode> {
    match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "meta" | "meta_only" | "metaonly" => Ok(CacheMode::MetaOnly),
        "full" => Ok(CacheMode::Full),
        "off" | "none" | "disabled" => Ok(CacheMode::Off),
        other => Err(to_py_err(
            py,
            CoreGehiError::invalid_input(format!(
                "Unknown cache_mode '{other}'; expected one of: 'meta', 'full', 'off'"
            )),
        )),
    }
}

pub fn parse_match_policy(py: Python<'_>, s: &str) -> PyResult<DateMatchPolicy> {
    DateMatchPolicy::parse_str(s).map_err(|e| to_py_err(py, e))
}

pub fn parse_compression(
    py: Python<'_>,
    s: &str,
    jpeg_quality: u8,
) -> PyResult<(Compression, bool)> {
    Compression::parse_with_passthrough(s, jpeg_quality).map_err(|e| to_py_err(py, e))
}

pub fn parse_resample_mode(py: Python<'_>, s: &str) -> PyResult<ResampleMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "nearest" => Ok(ResampleMode::Nearest),
        "bilinear" => Ok(ResampleMode::Bilinear),
        other => Err(to_py_err(
            py,
            CoreGehiError::invalid_input(format!(
                "Unknown resample_mode '{other}'; expected 'nearest' or 'bilinear'"
            )),
        )),
    }
}

pub fn parse_bigtiff(py: Python<'_>, s: &str) -> PyResult<BigTiffMode> {
    match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "auto" => Ok(BigTiffMode::Auto),
        "force" | "force_bigtiff" | "bigtiff" | "yes" | "true" => Ok(BigTiffMode::ForceBigTiff),
        "classic" | "no" | "false" => Ok(BigTiffMode::Classic),
        other => Err(to_py_err(
            py,
            CoreGehiError::invalid_input(format!(
                "Unknown bigtiff mode '{other}'; expected 'auto', 'force', or 'classic'"
            )),
        )),
    }
}

pub fn parse_clear_scope(py: Python<'_>, s: &str) -> PyResult<CacheClearScope> {
    match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "all" => Ok(CacheClearScope::All),
        "dbroot" | "db_root" => Ok(CacheClearScope::DbRoot),
        "packets" | "packet" | "qp" => Ok(CacheClearScope::Packets),
        "tiles" | "tile" => Ok(CacheClearScope::Tiles),
        "negative" | "neg" => Ok(CacheClearScope::Negative),
        other => Err(to_py_err(
            py,
            CoreGehiError::invalid_input(format!(
                "Unknown cache clear scope '{other}'; expected one of: 'all', 'dbroot', 'packets', 'tiles', 'negative'"
            )),
        )),
    }
}

pub fn parse_provenance_arg(
    py: Python<'_>,
    arg: Option<&Bound<'_, PyAny>>,
) -> PyResult<(bool, Option<PathBuf>)> {
    let Some(val) = arg else {
        return Ok((false, None));
    };
    if val.is_none() {
        return Ok((false, None));
    }
    if val.is_instance_of::<PyBool>() {
        let flag: bool = val.extract()?;
        return Ok((flag, None));
    }
    if let Ok(path) = val.extract::<PathBuf>() {
        return Ok((true, Some(path)));
    }
    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(
            "provenance_json must be a bool or output file path (str | PathLike)",
        ),
    ))
}

// ---------------------------------------------------------------------------
// Rich Domain Conversions
// ---------------------------------------------------------------------------

pub fn bbox_to_py<'py>(py: Python<'py>, b: BBox) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("west", b.west)?;
    d.set_item("south", b.south)?;
    d.set_item("east", b.east)?;
    d.set_item("north", b.north)?;
    Ok(d)
}

pub fn keyhole_tile_to_py<'py>(
    py: Python<'py>,
    tile: &KeyholeTile,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("path", &tile.path)?;
    d.set_item("row", tile.row)?;
    d.set_item("col", tile.col)?;
    d.set_item("level", tile.level)?;
    d.set_item("subindex", tile.subindex)?;
    d.set_item("bounds", bbox_to_py(py, tile.bounds())?)?;
    let (lon, lat) = tile.center();
    d.set_item("center", (lon, lat))?;
    Ok(d)
}

pub fn dated_record_to_py<'py>(
    py: Python<'py>,
    rec: &DatedTileRecord,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("date", rec.packed_date.to_iso())?;
    d.set_item("packed_date", rec.packed_date.0)?;
    d.set_item("epoch", rec.epoch)?;
    d.set_item("provider", rec.provider)?;
    d.set_item("is_default_layer", rec.is_default_layer)?;
    Ok(d)
}

pub fn tile_plan_to_py<'py>(py: Python<'py>, plan: &TilePlan) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("target_tile", keyhole_tile_to_py(py, &plan.target_tile)?)?;
    match &plan.got_tile {
        Some(t) => d.set_item("got_tile", keyhole_tile_to_py(py, t)?)?,
        None => d.set_item("got_tile", py.None())?,
    }
    match &plan.record {
        Some(r) => d.set_item("record", dated_record_to_py(py, r)?)?,
        None => d.set_item("record", py.None())?,
    }
    let candidates = PyList::empty(py);
    for c in &plan.candidates {
        candidates.append(dated_record_to_py(py, c)?)?;
    }
    d.set_item("candidates", candidates)?;
    d.set_item("url", &plan.url)?;
    d.set_item("is_fallback_zoom", plan.is_fallback_zoom)?;
    d.set_item("is_exact_date", plan.is_exact_date)?;
    d.set_item("is_cached", plan.is_cached)?;
    d.set_item("copyright", &plan.copyright)?;
    Ok(d)
}

pub fn py_to_tile_plan(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<TilePlan> {
    let json = py_to_json_value(py, obj)?;
    serde_json::from_value::<TilePlan>(json).map_err(|e| {
        to_py_err(
            py,
            CoreGehiError::invalid_input(format!("Invalid TilePlan dict: {e}")),
        )
    })
}

pub fn fetched_tile_to_py<'py>(py: Python<'py>, item: FetchedTile) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("plan", tile_plan_to_py(py, &item.plan)?)?;
    match &item.actual_record {
        Some(r) => {
            d.set_item("actual_record", dated_record_to_py(py, r)?)?;
            d.set_item("date", r.packed_date.to_iso())?;
        }
        None => {
            d.set_item("actual_record", py.None())?;
            d.set_item("date", py.None())?;
        }
    }
    match item.jpeg_bytes {
        Some(bytes) => d.set_item("jpeg", PyBytes::new(py, &bytes))?,
        None => d.set_item("jpeg", py.None())?,
    }
    match item.rgb {
        Some(rgb) => {
            let arr = Array3::from_shape_vec((TILE_SIZE, TILE_SIZE, 3), rgb.data).map_err(|e| {
                to_py_err(
                    py,
                    CoreGehiError::protocol(format!("Failed to shape decoded RGB tile array: {e}")),
                )
            })?;
            d.set_item("array", arr.into_pyarray(py))?;
        }
        None => d.set_item("array", py.None())?,
    }
    d.set_item("from_cache", item.from_cache)?;
    d.set_item("error", item.error)?;
    Ok(d)
}

pub fn quadtree_packet_to_py<'py>(
    py: Python<'py>,
    pkt: &QuadtreePacket,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("packet_epoch", pkt.packet_epoch)?;
    let nodes = PyDict::new(py);
    for (&subindex, node) in &pkt.nodes {
        let nd = PyDict::new(py);
        nd.set_item("cache_node_epoch", node.cache_node_epoch)?;
        nd.set_item("default_imagery_epoch", node.default_imagery_epoch)?;
        let dated = PyList::empty(py);
        for rec in &node.dated_tiles {
            dated.append(dated_record_to_py(py, rec)?)?;
        }
        nd.set_item("dated_tiles", dated)?;
        nodes.set_item(subindex, nd)?;
    }
    d.set_item("nodes", nodes)?;
    Ok(d)
}

pub fn raster_buffer_to_py<'py>(
    py: Python<'py>,
    buf: RasterBuffer,
) -> PyResult<(Bound<'py, PyArray3<u8>>, Bound<'py, PyDict>)> {
    let arr = Array3::from_shape_vec(
        (buf.height as usize, buf.width as usize, buf.bands),
        buf.data,
    )
    .map_err(|e| {
        to_py_err(
            py,
            CoreGehiError::protocol(format!("Failed to shape raster NumPy array: {e}")),
        )
    })?;
    let py_arr = arr.into_pyarray(py);

    let meta = PyDict::new(py);
    meta.set_item("width", buf.width)?;
    meta.set_item("height", buf.height)?;
    meta.set_item("bands", buf.bands)?;
    meta.set_item("crs", buf.crs)?;
    meta.set_item("geotransform", buf.grid.geotransform.to_vec())?;
    meta.set_item("bounds", bbox_to_py(py, buf.bounds)?)?;
    meta.set_item("pixel_size", buf.grid.pixel_size)?;
    meta.set_item("total_tiles", buf.total_tiles)?;
    meta.set_item("resolved_tiles", buf.resolved_tiles)?;
    meta.set_item("missing_tiles", buf.missing_tiles)?;
    meta.set_item("actual_dates", buf.actual_dates)?;

    Ok((py_arr, meta))
}

pub fn wayback_raster_buffer_to_py<'py>(
    py: Python<'py>,
    buf: gehi_core::provider::WaybackRasterBuffer,
) -> PyResult<(Bound<'py, PyArray3<u8>>, Bound<'py, PyDict>)> {
    let arr = Array3::from_shape_vec(
        (buf.height as usize, buf.width as usize, buf.bands),
        buf.data,
    )
    .map_err(|e| {
        to_py_err(
            py,
            CoreGehiError::protocol(format!("Failed to shape Wayback raster NumPy array: {e}")),
        )
    })?;
    let py_arr = arr.into_pyarray(py);

    let meta = PyDict::new(py);
    meta.set_item("source", "wayback")?;
    meta.set_item("width", buf.width)?;
    meta.set_item("height", buf.height)?;
    meta.set_item("bands", buf.bands)?;
    meta.set_item("crs", buf.crs)?;
    meta.set_item("geotransform", buf.geotransform.to_vec())?;
    meta.set_item("bounds", bbox_to_py(py, buf.bounds)?)?;
    meta.set_item("pixel_size", buf.geotransform[1])?;
    meta.set_item("release_num", buf.release_num)?;
    meta.set_item("release_date", &buf.release_date)?;
    meta.set_item("total_tiles", buf.total_tiles)?;
    meta.set_item("resolved_tiles", buf.resolved_tiles)?;
    meta.set_item("missing_tiles", buf.missing_tiles)?;
    meta.set_item("actual_dates", vec![buf.release_date])?;

    Ok((py_arr, meta))
}

pub type PyRenderedXyzTile<'py> = (
    Bound<'py, PyArray3<u8>>,
    Bound<'py, PyBytes>,
    Bound<'py, PyDict>,
);

pub fn rendered_xyz_to_py<'py>(
    py: Python<'py>,
    rendered: RenderedXyzTile,
) -> PyResult<PyRenderedXyzTile<'py>> {
    let arr = Array3::from_shape_vec((TILE_SIZE, TILE_SIZE, 4), rendered.rgba).map_err(|e| {
        to_py_err(
            py,
            CoreGehiError::protocol(format!("Failed to shape XYZ RGBA NumPy array: {e}")),
        )
    })?;
    let py_arr = arr.into_pyarray(py);
    let png = PyBytes::new(py, &rendered.png_bytes);

    let meta = PyDict::new(py);
    meta.set_item("z", rendered.z)?;
    meta.set_item("x", rendered.x)?;
    meta.set_item("y", rendered.y)?;
    meta.set_item("bounds", bbox_to_py(py, rendered.bounds)?)?;
    meta.set_item("source_tiles", rendered.source_tiles)?;
    meta.set_item("actual_dates", rendered.actual_dates)?;

    Ok((py_arr, png, meta))
}

pub fn encoded_xyz_meta_to_py<'py>(
    py: Python<'py>,
    encoded: &gehi_core::EncodedXyzTile,
) -> PyResult<Bound<'py, PyDict>> {
    let meta = PyDict::new(py);
    meta.set_item("content_type", encoded.content_type)?;
    meta.set_item("width", encoded.width)?;
    meta.set_item("height", encoded.height)?;
    meta.set_item("has_transparency", encoded.has_transparency)?;
    meta.set_item("source_tiles", encoded.source_tiles)?;
    meta.set_item("actual_dates", &encoded.actual_dates)?;
    meta.set_item("min_got_level", encoded.min_got_level)?;
    meta.set_item("max_got_level", encoded.max_got_level)?;
    meta.set_item("used_default_layer", encoded.used_default_layer)?;
    Ok(meta)
}

pub fn encoded_xyz_to_py<'py>(
    py: Python<'py>,
    encoded: gehi_core::EncodedXyzTile,
    z: u8,
    x: u32,
    y: u32,
    bounds: BBox,
) -> PyResult<PyRenderedXyzTile<'py>> {
    let (w, h, rgba) =
        gehi_core::raster::decode_encoded_xyz_to_rgba(&encoded.bytes, encoded.content_type)
            .map_err(|e| to_py_err(py, e))?;
    let arr = Array3::from_shape_vec((h as usize, w as usize, 4), rgba).map_err(|e| {
        to_py_err(
            py,
            CoreGehiError::protocol(format!("Failed to shape XYZ RGBA NumPy array: {e}")),
        )
    })?;
    let py_arr = arr.into_pyarray(py);
    let bytes = PyBytes::new(py, &encoded.bytes);
    let meta = encoded_xyz_meta_to_py(py, &encoded)?;
    meta.set_item("z", z)?;
    meta.set_item("x", x)?;
    meta.set_item("y", y)?;
    meta.set_item("tile_size", encoded.width)?;
    meta.set_item("bounds", bbox_to_py(py, bounds)?)?;
    Ok((py_arr, bytes, meta))
}

/// Bridges an optional Python callable into a `gehi_core::ProgressCallback`.
///
/// If Python signals (e.g. `KeyboardInterrupt`) fire or the callback raises any Python exception,
/// the original `PyErr` is preserved in `callback_err` (instead of being swallowed as
/// `CancelledError`) and the shared `cancel` flag is tripped so the Rust operation stops cleanly.
pub fn build_progress_callback(
    py: Python<'_>,
    cb: Option<&Bound<'_, PyAny>>,
    cancel: Arc<AtomicBool>,
    callback_err: Arc<Mutex<Option<PyErr>>>,
) -> PyResult<Option<ProgressCallback>> {
    let Some(callable) = cb else {
        return Ok(None);
    };
    if callable.is_none() {
        return Ok(None);
    }
    if !callable.is_callable() {
        return Err(to_py_err(
            py,
            CoreGehiError::invalid_input("progress_cb must be callable or None"),
        ));
    }
    let py_cb: Py<PyAny> = callable.clone().unbind();
    let rust_cb: ProgressCallback = Arc::new(move |ev: ProgressEvent| {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        Python::attach(|py| {
            if let Err(sig_err) = py.check_signals() {
                if let Ok(mut slot) = callback_err.lock()
                    && slot.is_none()
                {
                    *slot = Some(sig_err);
                }
                cancel.store(true, Ordering::Relaxed);
                return;
            }
            if let Ok(py_ev) = to_py_via_serde(py, &ev)
                && let Err(cb_err) = py_cb.call1(py, (py_ev,))
            {
                if let Ok(mut slot) = callback_err.lock()
                    && slot.is_none()
                {
                    *slot = Some(cb_err);
                }
                cancel.store(true, Ordering::Relaxed);
            }
        });
    });
    Ok(Some(rust_cb))
}
