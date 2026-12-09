use crate::error::{GehiError, Result};
use geo_types::{
    Coord, Geometry, GeometryCollection, Line, LineString, MultiLineString, MultiPoint,
    MultiPolygon, Point, Polygon, Rect, Triangle,
};
use std::path::{Path, PathBuf};
use std::process::Command;

/// WGS84 semi-major axis radius in meters for Spherical/Web Mercator (EPSG:3857).
const WEB_MERCATOR_RADIUS_M: f64 = 6_378_137.0;

/// Classification of a vector dataset's coordinate reference system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedCrs {
    /// Geographic WGS84 (EPSG:4326 / OGC:CRS84) — zero-cost passthrough.
    Wgs84,
    /// Spherical Web Mercator (EPSG:3857 / 900913 / 102100) — exact pure-Rust analytical inverse.
    WebMercator,
    /// Any other CRS — requires external `ogr2ogr` reprojection to EPSG:4326.
    Other(String),
}

/// Classifies a WKT CRS string (e.g., from a `.prj` file or `gpkg_spatial_ref_sys.definition`).
pub fn detect_crs_from_wkt(wkt: &str) -> DetectedCrs {
    let trimmed = wkt.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("undefined") {
        return DetectedCrs::Wgs84;
    }

    let upper = trimmed.to_ascii_uppercase();
    let is_projected = upper.starts_with("PROJCS[")
        || upper.starts_with("PROJCRS[")
        || upper.contains("PROJCS[")
        || upper.contains("PROJCRS[");

    if is_projected {
        if upper.contains("3857")
            || upper.contains("900913")
            || upper.contains("102100")
            || upper.contains("102113")
            || upper.contains("3785")
            || upper.contains("PSEUDO_MERCATOR")
            || upper.contains("PSEUDO-MERCATOR")
            || upper.contains("PSEUDO MERCATOR")
            || upper.contains("WEB_MERCATOR")
            || upper.contains("WEB MERCATOR")
        {
            return DetectedCrs::WebMercator;
        }
        let summary = trimmed.chars().take(120).collect::<String>();
        return DetectedCrs::Other(summary);
    }

    if upper.contains("4326")
        || upper.contains("WGS_1984")
        || upper.contains("WGS 84")
        || upper.contains("WGS84")
        || upper.contains("CRS84")
    {
        return DetectedCrs::Wgs84;
    }

    let summary = trimmed.chars().take(120).collect::<String>();
    DetectedCrs::Other(summary)
}

/// Classifies a GeoPackage SRS entry from its `srs_id`, authority metadata, and WKT definition.
pub fn detect_crs_from_srid(
    srs_id: i32,
    organization: Option<&str>,
    org_coordsys_id: Option<i32>,
    definition: Option<&str>,
) -> DetectedCrs {
    if srs_id == 4326
        || (organization.is_some_and(|o| o.eq_ignore_ascii_case("EPSG"))
            && org_coordsys_id == Some(4326))
        || (organization.is_some_and(|o| o.eq_ignore_ascii_case("OGC"))
            && org_coordsys_id == Some(84))
    {
        return DetectedCrs::Wgs84;
    }

    if srs_id == 3857
        || srs_id == 900913
        || srs_id == 102100
        || (organization.is_some_and(|o| o.eq_ignore_ascii_case("EPSG"))
            && org_coordsys_id == Some(3857))
    {
        return DetectedCrs::WebMercator;
    }

    if let Some(def) = definition {
        let trimmed = def.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("undefined") {
            return detect_crs_from_wkt(trimmed);
        }
    }

    if srs_id <= 0 {
        // Undefined/default geographic in GPKG
        return DetectedCrs::Wgs84;
    }

    DetectedCrs::Other(format!("SRID:{srs_id}"))
}

/// Exact analytical inverse Spherical Web Mercator (EPSG:3857) -> WGS84 (EPSG:4326) `(lon, lat)`.
#[inline]
pub fn web_mercator_to_wgs84(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / WEB_MERCATOR_RADIUS_M)
        .to_degrees()
        .clamp(-180.0, 180.0);
    let lat = (2.0 * (y / WEB_MERCATOR_RADIUS_M).exp().atan() - std::f64::consts::FRAC_PI_2)
        .to_degrees()
        .clamp(-90.0, 90.0);
    (lon, lat)
}

#[inline]
fn map_coord_3857_to_4326(c: Coord<f64>) -> Coord<f64> {
    let (lon, lat) = web_mercator_to_wgs84(c.x, c.y);
    Coord { x: lon, y: lat }
}

fn map_linestring_3857_to_4326(ls: LineString<f64>) -> LineString<f64> {
    LineString::new(ls.0.into_iter().map(map_coord_3857_to_4326).collect())
}

fn map_polygon_3857_to_4326(poly: Polygon<f64>) -> Polygon<f64> {
    let (ext, ints) = poly.into_inner();
    let new_ext = map_linestring_3857_to_4326(ext);
    let new_ints = ints.into_iter().map(map_linestring_3857_to_4326).collect();
    Polygon::new(new_ext, new_ints)
}

/// Reprojects any `geo_types::Geometry<f64>` from EPSG:3857 meters to EPSG:4326 degrees in pure Rust.
pub fn reproject_geometry_web_mercator_to_wgs84(geom: Geometry<f64>) -> Geometry<f64> {
    match geom {
        Geometry::Point(p) => Geometry::Point(Point::from(map_coord_3857_to_4326(p.0))),
        Geometry::Line(l) => Geometry::Line(Line::new(
            map_coord_3857_to_4326(l.start),
            map_coord_3857_to_4326(l.end),
        )),
        Geometry::LineString(ls) => Geometry::LineString(map_linestring_3857_to_4326(ls)),
        Geometry::Polygon(p) => Geometry::Polygon(map_polygon_3857_to_4326(p)),
        Geometry::MultiPoint(mp) => Geometry::MultiPoint(MultiPoint::new(
            mp.0.into_iter()
                .map(|p| Point::from(map_coord_3857_to_4326(p.0)))
                .collect(),
        )),
        Geometry::MultiLineString(mls) => Geometry::MultiLineString(MultiLineString::new(
            mls.0.into_iter().map(map_linestring_3857_to_4326).collect(),
        )),
        Geometry::MultiPolygon(mpoly) => Geometry::MultiPolygon(MultiPolygon::new(
            mpoly.0.into_iter().map(map_polygon_3857_to_4326).collect(),
        )),
        Geometry::GeometryCollection(gc) => {
            Geometry::GeometryCollection(GeometryCollection::new_from(
                gc.0.into_iter()
                    .map(reproject_geometry_web_mercator_to_wgs84)
                    .collect(),
            ))
        }
        Geometry::Rect(r) => Geometry::Rect(Rect::new(
            map_coord_3857_to_4326(r.min()),
            map_coord_3857_to_4326(r.max()),
        )),
        Geometry::Triangle(t) => Geometry::Triangle(Triangle::new(
            map_coord_3857_to_4326(t.v1()),
            map_coord_3857_to_4326(t.v2()),
            map_coord_3857_to_4326(t.v3()),
        )),
    }
}

/// Discovers an external `ogr2ogr` binary from `explicit_bin`, `OGR2OGR_BIN`, `PATH`, or `CONDA_PREFIX`.
pub fn discover_ogr2ogr(explicit_bin: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit_bin {
        return p.is_file().then(|| p.to_path_buf());
    }

    if let Some(env_bin) = std::env::var_os("OGR2OGR_BIN")
        && !env_bin.is_empty()
    {
        let candidate = PathBuf::from(env_bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    let exe_name = if cfg!(windows) {
        "ogr2ogr.exe"
    } else {
        "ogr2ogr"
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(conda_prefix) = std::env::var_os("CONDA_PREFIX") {
        let base = PathBuf::from(conda_prefix);
        for rel in [
            Path::new("Library").join("bin").join(exe_name),
            Path::new("bin").join(exe_name),
        ] {
            let candidate = base.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Rejects paths starting with `-` (or whose filename starts with `-`) to prevent CLI flag injection.
pub fn validate_safe_cli_path(path: &Path, label: &str) -> Result<()> {
    let raw = path.to_string_lossy();
    if raw.starts_with('-')
        || path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('-'))
    {
        return Err(GehiError::invalid_input(format!(
            "Invalid {label} path '{}': paths starting with '-' are rejected for CLI safety",
            path.display()
        )));
    }
    Ok(())
}

/// Reprojects an arbitrary vector file to EPSG:4326 GeoJSON via external `ogr2ogr`.
pub fn reproject_file_to_geojson_wgs84(path: &Path, ogr2ogr_bin: Option<&Path>) -> Result<String> {
    validate_safe_cli_path(path, "vector input")?;

    if !path.is_file() {
        return Err(GehiError::io(format!(
            "Vector input file does not exist: '{}'",
            path.display()
        )));
    }

    let bin = discover_ogr2ogr(ogr2ogr_bin).ok_or_else(|| {
        GehiError::io(format!(
            "Cannot reproject '{}' from non-WGS84/non-WebMercator CRS: ogr2ogr not found in OGR2OGR_BIN, PATH, or CONDA_PREFIX",
            path.display()
        ))
        .with_hint(
            "Install GDAL/OGR, set OGR2OGR_BIN, activate a Conda environment with GDAL, or reproject the vector file to EPSG:4326 / EPSG:3857.",
        )
    })?;

    let output = Command::new(&bin)
        .arg("-t_srs")
        .arg("EPSG:4326")
        .arg("-f")
        .arg("GeoJSON")
        .arg("/vsistdout/")
        .arg(path)
        .output()
        .map_err(|e| GehiError::io(format!("Failed to spawn ogr2ogr '{}': {e}", bin.display())))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GehiError::io(format!(
            "ogr2ogr exited with status {} while reprojecting '{}': {}",
            output.status,
            path.display(),
            stderr.trim()
        )));
    }

    String::from_utf8(output.stdout).map_err(|e| {
        GehiError::io(format!(
            "ogr2ogr returned non-UTF-8 GeoJSON for '{}': {e}",
            path.display()
        ))
    })
}
