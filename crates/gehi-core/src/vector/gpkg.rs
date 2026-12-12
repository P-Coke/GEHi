use crate::error::{GehiError, Result};
use crate::tile::Aoi;
use crate::vector::reproject::{
    DetectedCrs, detect_crs_from_srid, reproject_geometry_web_mercator_to_wgs84,
    reproject_layer_to_geojson_wgs84,
};
use crate::vector::{VectorFeature, parse_geojson_features, resolve_feature_id};
use geo_types::{
    Coord, Geometry, GeometryCollection, LineString, MultiLineString, MultiPoint, MultiPolygon,
    Point, Polygon,
};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Number, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Reads all vector features from an OGC GeoPackage (`.gpkg`) file using bundled `rusqlite`.
///
/// - Reads `gpkg_geometry_columns`, `gpkg_contents`, and `gpkg_spatial_ref_sys`.
/// - Parses GeoPackage Binary (`GP`) headers + ISO/EWKB geometries (`Polygon`, `MultiPolygon`,
///   `Point`, `LineString`, etc., including 2D/Z/M/ZM).
/// - Automatically reprojects EPSG:3857 in pure Rust or delegates other non-WGS84 CRS to `ogr2ogr`.
pub fn read_gpkg_features(path: &Path, id_field: Option<&str>) -> Result<Vec<VectorFeature>> {
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| {
            GehiError::io(format!(
                "Failed to open GeoPackage '{}': {e}",
                path.display()
            ))
        })?;

    // Discover vector feature layers via gpkg_geometry_columns + gpkg_contents.
    let mut layer_stmt = conn
        .prepare(
            "SELECT gc.table_name, gc.column_name, gc.srs_id
             FROM gpkg_geometry_columns gc
             LEFT JOIN gpkg_contents c ON c.table_name = gc.table_name
             WHERE c.data_type IS NULL OR lower(c.data_type) = 'features'
             ORDER BY gc.table_name",
        )
        .map_err(|e| {
            GehiError::invalid_input(format!(
                "GeoPackage '{}' is missing valid gpkg_geometry_columns metadata: {e}",
                path.display()
            ))
        })?;

    let layers: Vec<(String, String, i32)> = layer_stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(|e| {
            GehiError::invalid_input(format!(
                "Failed to query gpkg_geometry_columns in '{}': {e}",
                path.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| {
            GehiError::invalid_input(format!(
                "Failed to read gpkg_geometry_columns rows in '{}': {e}",
                path.display()
            ))
        })?;

    if layers.is_empty() {
        return Err(GehiError::invalid_input(format!(
            "GeoPackage '{}' contains no vector feature layers",
            path.display()
        )));
    }

    // Classify CRS per layer so mixed-CRS and multi-layer GeoPackages preserve every layer.
    let mut layer_crs = Vec::with_capacity(layers.len());
    for (_, _, srs_id) in &layers {
        layer_crs.push(lookup_gpkg_srs(&conn, *srs_id));
    }

    let mut features = Vec::new();
    for ((table_name, geom_col, _), crs) in layers.into_iter().zip(layer_crs) {
        if matches!(crs, DetectedCrs::Other(_)) {
            let geojson_str = reproject_layer_to_geojson_wgs84(path, Some(&table_name), None)?;
            match parse_geojson_features(&geojson_str, id_field) {
                Ok(mut layer_feats) => {
                    // Re-resolve auto-generated fallback IDs (`feature_XXXX`) so multi-layer IDs stay unique.
                    for feat in &mut layer_feats {
                        if feat.id.starts_with("feature_") && id_field.is_none() {
                            feat.id =
                                resolve_feature_id(None, None, &feat.properties, features.len());
                        }
                        features.push(feat.clone());
                    }
                }
                Err(err) if err.message.contains("contains no features") => continue,
                Err(err) => return Err(err),
            }
            continue;
        }
        let sql = format!("SELECT * FROM {}", quote_sqlite_ident(&table_name));
        let mut stmt = conn.prepare(&sql).map_err(|e| {
            GehiError::invalid_input(format!(
                "Failed to query GeoPackage feature table '{table_name}': {e}"
            ))
        })?;

        let col_names: Vec<String> = stmt.column_names().map(ToString::to_string).collect();
        let geom_col_idx = col_names
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&geom_col))
            .ok_or_else(|| {
                GehiError::invalid_input(format!(
                    "Geometry column '{geom_col}' not found in GeoPackage table '{table_name}'"
                ))
            })?;

        let mut rows = stmt.query([]).map_err(|e| {
            GehiError::io(format!(
                "Failed to iterate GeoPackage table '{table_name}': {e}"
            ))
        })?;

        while let Some(row) = rows.next().map_err(|e| {
            GehiError::io(format!(
                "Failed to read row from GeoPackage table '{table_name}': {e}"
            ))
        })? {
            let geom_blob = match row.get_ref(geom_col_idx).map_err(|e| {
                GehiError::invalid_input(format!(
                    "Failed to read geometry column '{geom_col}' in '{table_name}': {e}"
                ))
            })? {
                ValueRef::Blob(b) => b,
                ValueRef::Null => continue,
                other => {
                    return Err(GehiError::invalid_input(format!(
                        "Expected BLOB in GeoPackage geometry column '{geom_col}', got {:?}",
                        other.data_type()
                    )));
                }
            };

            let Some((blob_srs_id, mut geom)) = parse_gpkg_binary(geom_blob)? else {
                // Empty geometry flag set
                continue;
            };

            // Respect per-geometry SRS if it indicates WebMercator
            let effective_crs = if blob_srs_id == 3857 || blob_srs_id == 900913 {
                DetectedCrs::WebMercator
            } else {
                crs.clone()
            };
            if matches!(effective_crs, DetectedCrs::WebMercator) {
                geom = reproject_geometry_web_mercator_to_wgs84(geom);
            }

            let mut properties = BTreeMap::new();
            for (idx, col_name) in col_names.iter().enumerate() {
                if idx == geom_col_idx {
                    continue;
                }
                if let Ok(vref) = row.get_ref(idx) {
                    properties.insert(col_name.clone(), sqlite_value_to_json(vref));
                }
            }

            let aoi = Aoi::from_geometry(geom)?;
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
            "GeoPackage '{}' contains no non-empty vector features",
            path.display()
        )));
    }

    Ok(features)
}

fn lookup_gpkg_srs(conn: &Connection, srs_id: i32) -> DetectedCrs {
    let row = conn.query_row(
        "SELECT organization, organization_coordsys_id, definition
         FROM gpkg_spatial_ref_sys
         WHERE srs_id = ?1",
        [srs_id],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<i32>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        },
    );

    match row {
        Ok((org, org_id, def)) => {
            detect_crs_from_srid(srs_id, org.as_deref(), org_id, def.as_deref())
        }
        Err(_) => detect_crs_from_srid(srs_id, None, None, None),
    }
}

fn quote_sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sqlite_value_to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Number(Number::from(i)),
        ValueRef::Real(f) => Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(format!("<blob:{} bytes>", bytes.len())),
    }
}

/// Parses a GeoPackage Binary Geometry header (`GP` magic + flags + SRS ID + optional envelope)
/// followed by standard ISO/EWKB geometry bytes.
///
/// Returns `Ok(None)` if the GeoPackage header's empty-geometry flag is set.
pub(crate) fn parse_gpkg_binary(blob: &[u8]) -> Result<Option<(i32, Geometry<f64>)>> {
    if blob.len() < 8 {
        return Err(GehiError::invalid_input(format!(
            "GeoPackage geometry blob too short ({} bytes, expected >= 8)",
            blob.len()
        )));
    }
    if blob[0] != b'G' || blob[1] != b'P' {
        return Err(GehiError::invalid_input(
            "Invalid GeoPackage geometry magic (expected 'GP')",
        ));
    }

    let flags = blob[3];
    let little_endian = (flags & 0x01) != 0;
    let envelope_indicator = (flags >> 1) & 0x07;
    let is_empty = (flags & 0x10) != 0;

    let srs_id = if little_endian {
        i32::from_le_bytes([blob[4], blob[5], blob[6], blob[7]])
    } else {
        i32::from_be_bytes([blob[4], blob[5], blob[6], blob[7]])
    };

    let envelope_bytes: usize = match envelope_indicator {
        0 => 0,
        1 => 32, // minx, maxx, miny, maxy
        2 => 48, // + minz, maxz
        3 => 48, // + minm, maxm
        4 => 64, // + minz, maxz, minm, maxm
        other => {
            return Err(GehiError::invalid_input(format!(
                "Invalid GeoPackage binary envelope indicator: {other}"
            )));
        }
    };

    let wkb_offset = 8 + envelope_bytes;
    if blob.len() < wkb_offset {
        return Err(GehiError::invalid_input(format!(
            "GeoPackage geometry blob truncated before WKB payload (len={}, need>={wkb_offset})",
            blob.len()
        )));
    }

    if is_empty {
        return Ok(None);
    }

    let mut cursor = WkbCursor {
        data: &blob[wkb_offset..],
        pos: 0,
    };
    let geom = cursor.read_geometry()?;
    Ok(Some((srs_id, geom)))
}

struct WkbCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> WkbCursor<'a> {
    fn read_u8(&mut self) -> Result<u8> {
        if self.pos >= self.data.len() {
            return Err(GehiError::invalid_input("Unexpected EOF while parsing WKB"));
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_u32(&mut self, le: bool) -> Result<u32> {
        if self.pos + 4 > self.data.len() {
            return Err(GehiError::invalid_input(
                "Unexpected EOF reading u32 in WKB",
            ));
        }
        let bytes = [
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ];
        self.pos += 4;
        Ok(if le {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    }

    fn read_f64(&mut self, le: bool) -> Result<f64> {
        if self.pos + 8 > self.data.len() {
            return Err(GehiError::invalid_input(
                "Unexpected EOF reading f64 in WKB",
            ));
        }
        let bytes = [
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
            self.data[self.pos + 4],
            self.data[self.pos + 5],
            self.data[self.pos + 6],
            self.data[self.pos + 7],
        ];
        self.pos += 8;
        let val = if le {
            f64::from_le_bytes(bytes)
        } else {
            f64::from_be_bytes(bytes)
        };
        if !val.is_finite() {
            return Err(GehiError::invalid_input("Non-finite coordinate in WKB"));
        }
        Ok(val)
    }

    fn read_coord(&mut self, le: bool, has_z: bool, has_m: bool) -> Result<Coord<f64>> {
        let x = self.read_f64(le)?;
        let y = self.read_f64(le)?;
        if has_z {
            let _z = self.read_f64(le)?;
        }
        if has_m {
            let _m = self.read_f64(le)?;
        }
        Ok(Coord { x, y })
    }

    fn read_ring(&mut self, le: bool, has_z: bool, has_m: bool) -> Result<LineString<f64>> {
        let num_pts = self.read_u32(le)? as usize;
        if num_pts > 10_000_000 {
            return Err(GehiError::budget_exceeded(format!(
                "WKB ring point count {num_pts} exceeds safety limit"
            )));
        }
        let mut coords = Vec::with_capacity(num_pts);
        for _ in 0..num_pts {
            coords.push(self.read_coord(le, has_z, has_m)?);
        }
        Ok(LineString::new(coords))
    }

    fn read_polygon_body(&mut self, le: bool, has_z: bool, has_m: bool) -> Result<Polygon<f64>> {
        let num_rings = self.read_u32(le)? as usize;
        if num_rings == 0 {
            return Err(GehiError::invalid_input("WKB Polygon has 0 rings"));
        }
        if num_rings > 1_000_000 {
            return Err(GehiError::budget_exceeded(format!(
                "WKB Polygon ring count {num_rings} exceeds safety limit"
            )));
        }
        let exterior = self.read_ring(le, has_z, has_m)?;
        let mut interiors = Vec::with_capacity(num_rings - 1);
        for _ in 1..num_rings {
            interiors.push(self.read_ring(le, has_z, has_m)?);
        }
        Ok(Polygon::new(exterior, interiors))
    }

    fn read_geometry(&mut self) -> Result<Geometry<f64>> {
        let byte_order = self.read_u8()?;
        let le = match byte_order {
            0 => false,
            1 => true,
            other => {
                return Err(GehiError::invalid_input(format!(
                    "Invalid WKB byte order marker: {other}"
                )));
            }
        };

        let raw_type = self.read_u32(le)?;

        // Handle both EWKB flags (0x80000000 Z, 0x40000000 M, 0x20000000 SRID)
        // and ISO SQL/MM WKB type codes (1000=Z, 2000=M, 3000=ZM).
        let ewkb_z = (raw_type & 0x8000_0000) != 0;
        let ewkb_m = (raw_type & 0x4000_0000) != 0;
        let ewkb_srid = (raw_type & 0x2000_0000) != 0;
        if ewkb_srid {
            let _srid = self.read_u32(le)?;
        }

        let stripped = raw_type & 0x0FFF_FFFF;
        let iso_dim = stripped / 1000;
        let base_type = stripped % 1000;
        let has_z = ewkb_z || iso_dim == 1 || iso_dim == 3;
        let has_m = ewkb_m || iso_dim == 2 || iso_dim == 3;

        match base_type {
            1 => {
                // Point
                let c = self.read_coord(le, has_z, has_m)?;
                Ok(Geometry::Point(Point::from(c)))
            }
            2 => {
                // LineString
                let ls = self.read_ring(le, has_z, has_m)?;
                Ok(Geometry::LineString(ls))
            }
            3 => {
                // Polygon
                let poly = self.read_polygon_body(le, has_z, has_m)?;
                Ok(Geometry::Polygon(poly))
            }
            4 => {
                // MultiPoint
                let count = self.read_u32(le)? as usize;
                let mut pts = Vec::with_capacity(count);
                for _ in 0..count {
                    match self.read_geometry()? {
                        Geometry::Point(p) => pts.push(p),
                        other => {
                            return Err(GehiError::invalid_input(format!(
                                "Expected Point inside WKB MultiPoint, got {other:?}"
                            )));
                        }
                    }
                }
                Ok(Geometry::MultiPoint(MultiPoint::new(pts)))
            }
            5 => {
                // MultiLineString
                let count = self.read_u32(le)? as usize;
                let mut lines = Vec::with_capacity(count);
                for _ in 0..count {
                    match self.read_geometry()? {
                        Geometry::LineString(ls) => lines.push(ls),
                        other => {
                            return Err(GehiError::invalid_input(format!(
                                "Expected LineString inside WKB MultiLineString, got {other:?}"
                            )));
                        }
                    }
                }
                Ok(Geometry::MultiLineString(MultiLineString::new(lines)))
            }
            6 => {
                // MultiPolygon
                let count = self.read_u32(le)? as usize;
                let mut polys = Vec::with_capacity(count);
                for _ in 0..count {
                    match self.read_geometry()? {
                        Geometry::Polygon(p) => polys.push(p),
                        other => {
                            return Err(GehiError::invalid_input(format!(
                                "Expected Polygon inside WKB MultiPolygon, got {other:?}"
                            )));
                        }
                    }
                }
                Ok(Geometry::MultiPolygon(MultiPolygon::new(polys)))
            }
            7 => {
                // GeometryCollection
                let count = self.read_u32(le)? as usize;
                let mut geoms = Vec::with_capacity(count);
                for _ in 0..count {
                    geoms.push(self.read_geometry()?);
                }
                Ok(Geometry::GeometryCollection(GeometryCollection::new_from(
                    geoms,
                )))
            }
            other => Err(GehiError::invalid_input(format!(
                "Unsupported WKB geometry type code: {other} (raw={raw_type})"
            ))),
        }
    }
}
