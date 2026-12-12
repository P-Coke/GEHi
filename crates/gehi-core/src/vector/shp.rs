use crate::error::{GehiError, Result};
use crate::tile::Aoi;
use crate::vector::reproject::{
    DetectedCrs, detect_crs_from_wkt, reproject_file_to_geojson_wgs84,
    reproject_geometry_web_mercator_to_wgs84,
};
use crate::vector::{VectorFeature, parse_geojson_features, resolve_feature_id};
use geo::Contains;
use geo_types::{
    Coord, Geometry, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon,
};
use serde_json::{Number, Value};
use shapefile::dbase::{FieldValue, Record};
use shapefile::{PolygonRing, Shape};
use std::collections::BTreeMap;
use std::path::Path;
use tracing::warn;

/// Reads all vector features from an Esri Shapefile (`.shp`, with optional `.dbf` and `.prj`).
///
/// - Inspects sibling `.prj` WKT when present:
///   - WGS84 (`EPSG:4326`) -> zero-cost passthrough.
///   - Web Mercator (`EPSG:3857`) -> exact pure-Rust analytical inverse.
///   - Any other CRS -> delegates to `ogr2ogr -t_srs EPSG:4326 -f GeoJSON /vsistdout/`.
pub fn read_shp_features(path: &Path, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let prj_path = path.with_extension("prj");
    let missing_prj = !prj_path.is_file();
    let crs = if !missing_prj {
        let prj_wkt = std::fs::read_to_string(&prj_path).map_err(|e| {
            GehiError::io(format!(
                "Failed to read Shapefile projection '{}': {e}",
                prj_path.display()
            ))
        })?;
        detect_crs_from_wkt(&prj_wkt)
    } else {
        warn!(
            path = %path.display(),
            "Shapefile is missing sibling .prj file; assuming EPSG:4326 WGS84 coordinates"
        );
        DetectedCrs::Wgs84
    };

    if matches!(crs, DetectedCrs::Other(_)) {
        let geojson_str = reproject_file_to_geojson_wgs84(path, None)?;
        return parse_geojson_features(&geojson_str, id_field);
    }

    let dbf_path = path.with_extension("dbf");
    let mut features = Vec::new();

    if dbf_path.is_file() {
        let mut reader = shapefile::Reader::from_path(path).map_err(|e| {
            GehiError::invalid_input(format!(
                "Failed to open Shapefile '{}': {e}",
                path.display()
            ))
        })?;

        for item in reader.iter_shapes_and_records() {
            let (shape, record) = item.map_err(|e| {
                GehiError::invalid_input(format!(
                    "Failed to read shape/record from Shapefile '{}': {e}",
                    path.display()
                ))
            })?;
            let Some(mut geom) = shape_to_geometry(shape)? else {
                continue;
            };
            if matches!(crs, DetectedCrs::WebMercator) {
                geom = reproject_geometry_web_mercator_to_wgs84(geom);
            }
            let properties = dbf_record_to_properties(record);
            let aoi = Aoi::from_geometry(geom).map_err(|e| {
                if missing_prj {
                    e.with_hint(
                        "Shapefile has no sibling .prj file so coordinates were interpreted as EPSG:4326 degrees; provide a .prj file or reproject to EPSG:4326.",
                    )
                } else {
                    e
                }
            })?;
            let id = resolve_feature_id(id_field, None, &properties, features.len());
            features.push(VectorFeature {
                id,
                properties,
                aoi,
            });
        }
    } else {
        let mut reader = shapefile::ShapeReader::from_path(path).map_err(|e| {
            GehiError::invalid_input(format!(
                "Failed to open Shapefile geometry '{}': {e}",
                path.display()
            ))
        })?;

        for item in reader.iter_shapes() {
            let shape = item.map_err(|e| {
                GehiError::invalid_input(format!(
                    "Failed to read shape from Shapefile '{}': {e}",
                    path.display()
                ))
            })?;
            let Some(mut geom) = shape_to_geometry(shape)? else {
                continue;
            };
            if matches!(crs, DetectedCrs::WebMercator) {
                geom = reproject_geometry_web_mercator_to_wgs84(geom);
            }
            let properties = BTreeMap::new();
            let aoi = Aoi::from_geometry(geom).map_err(|e| {
                if missing_prj {
                    e.with_hint(
                        "Shapefile has no sibling .prj file so coordinates were interpreted as EPSG:4326 degrees; provide a .prj file or reproject to EPSG:4326.",
                    )
                } else {
                    e
                }
            })?;
            let id = resolve_feature_id(id_field, None, &properties, features.len());
            features.push(VectorFeature {
                id,
                properties,
                aoi,
            });
        }
    }

    if features.is_empty() {
        return Err(GehiError::invalid_input(format!(
            "Shapefile '{}' contains no non-null geometries",
            path.display()
        )));
    }

    Ok(features)
}

fn dbf_record_to_properties(record: Record) -> BTreeMap<String, Value> {
    let mut props = BTreeMap::new();
    for (name, field_val) in record.into_iter() {
        let json_val = match field_val {
            FieldValue::Character(opt) => opt
                .map(|s| Value::String(s.trim().to_string()))
                .unwrap_or(Value::Null),
            FieldValue::Numeric(opt) => opt
                .and_then(Number::from_f64)
                .map_or(Value::Null, Value::Number),
            FieldValue::Logical(opt) => opt.map_or(Value::Null, Value::Bool),
            FieldValue::Date(opt) => opt
                .map(|d| Value::String(format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())))
                .unwrap_or(Value::Null),
            FieldValue::Float(opt) => opt
                .and_then(|v| Number::from_f64(f64::from(v)))
                .map_or(Value::Null, Value::Number),
            FieldValue::Integer(i) => Value::Number(Number::from(i)),
            FieldValue::Currency(v) | FieldValue::Double(v) => {
                Number::from_f64(v).map_or(Value::Null, Value::Number)
            }
            FieldValue::DateTime(dt) => Value::String(format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                dt.date().year(),
                dt.date().month(),
                dt.date().day(),
                dt.time().hours(),
                dt.time().minutes(),
                dt.time().seconds()
            )),
            FieldValue::Memo(s) => Value::String(s.trim().to_string()),
        };
        props.insert(name, json_val);
    }
    props
}

fn rings_to_geometry<P, F>(rings: &[PolygonRing<P>], to_coord: F) -> Result<Option<Geometry<f64>>>
where
    F: Fn(&P) -> Coord<f64>,
{
    let mut outers: Vec<Polygon<f64>> = Vec::new();
    let mut inners: Vec<LineString<f64>> = Vec::new();

    for ring in rings {
        let coords: Vec<Coord<f64>> = ring.points().iter().map(&to_coord).collect();
        if coords.len() < 3 {
            continue;
        }
        let ls = LineString::new(coords);
        match ring {
            PolygonRing::Outer(_) => outers.push(Polygon::new(ls, Vec::new())),
            PolygonRing::Inner(_) => inners.push(ls),
        }
    }

    if outers.is_empty() && !inners.is_empty() {
        // Fallback for non-standard winding order: treat first ring as outer.
        let mut iter = inners.into_iter();
        let first = iter.next().unwrap();
        outers.push(Polygon::new(first, iter.collect()));
    } else if !inners.is_empty() {
        for hole in inners {
            let mut assigned = false;
            if let Some(first_pt) = hole.0.first().copied() {
                let probe = Point::from(first_pt);
                for outer in &mut outers {
                    if outer.contains(&probe) {
                        let (ext, mut existing_holes) = outer.clone().into_inner();
                        existing_holes.push(hole.clone());
                        *outer = Polygon::new(ext, existing_holes);
                        assigned = true;
                        break;
                    }
                }
            }
            if !assigned && let Some(last_outer) = outers.last_mut() {
                let (ext, mut existing_holes) = last_outer.clone().into_inner();
                existing_holes.push(hole);
                *last_outer = Polygon::new(ext, existing_holes);
            }
        }
    }

    if outers.is_empty() {
        Ok(None)
    } else if outers.len() == 1 {
        Ok(Some(Geometry::Polygon(outers.into_iter().next().unwrap())))
    } else {
        Ok(Some(Geometry::MultiPolygon(MultiPolygon::new(outers))))
    }
}

fn shape_to_geometry(shape: Shape) -> Result<Option<Geometry<f64>>> {
    match shape {
        Shape::NullShape => Ok(None),
        Shape::Point(p) => Ok(Some(Geometry::Point(Point::new(p.x, p.y)))),
        Shape::PointM(p) => Ok(Some(Geometry::Point(Point::new(p.x, p.y)))),
        Shape::PointZ(p) => Ok(Some(Geometry::Point(Point::new(p.x, p.y)))),
        Shape::Multipoint(mp) => Ok(Some(Geometry::MultiPoint(MultiPoint::new(
            mp.points().iter().map(|p| Point::new(p.x, p.y)).collect(),
        )))),
        Shape::MultipointM(mp) => Ok(Some(Geometry::MultiPoint(MultiPoint::new(
            mp.points().iter().map(|p| Point::new(p.x, p.y)).collect(),
        )))),
        Shape::MultipointZ(mp) => Ok(Some(Geometry::MultiPoint(MultiPoint::new(
            mp.points().iter().map(|p| Point::new(p.x, p.y)).collect(),
        )))),
        Shape::Polyline(pl) => Ok(Some(Geometry::MultiLineString(MultiLineString::new(
            pl.parts()
                .iter()
                .map(|part| {
                    LineString::new(part.iter().map(|p| Coord { x: p.x, y: p.y }).collect())
                })
                .collect(),
        )))),
        Shape::PolylineM(pl) => Ok(Some(Geometry::MultiLineString(MultiLineString::new(
            pl.parts()
                .iter()
                .map(|part| {
                    LineString::new(part.iter().map(|p| Coord { x: p.x, y: p.y }).collect())
                })
                .collect(),
        )))),
        Shape::PolylineZ(pl) => Ok(Some(Geometry::MultiLineString(MultiLineString::new(
            pl.parts()
                .iter()
                .map(|part| {
                    LineString::new(part.iter().map(|p| Coord { x: p.x, y: p.y }).collect())
                })
                .collect(),
        )))),
        Shape::Polygon(poly) => rings_to_geometry(poly.rings(), |p| Coord { x: p.x, y: p.y }),
        Shape::PolygonM(poly) => rings_to_geometry(poly.rings(), |p| Coord { x: p.x, y: p.y }),
        Shape::PolygonZ(poly) => rings_to_geometry(poly.rings(), |p| Coord { x: p.x, y: p.y }),
        Shape::Multipatch(_) => Err(GehiError::invalid_input(
            "Shapefile Multipatch geometry is not supported for 2D AOI extraction",
        )),
    }
}
