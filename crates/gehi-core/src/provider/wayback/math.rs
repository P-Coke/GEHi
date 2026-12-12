use super::{
    MAX_ENUMERATED_WAYBACK_TILES, WAYBACK_MAX_ZOOM, WEB_MERCATOR_HALF_WORLD, WEB_MERCATOR_MAX_LAT,
    WEB_MERCATOR_RADIUS, WEB_MERCATOR_WORLD_SPAN, WaybackTile,
};
use crate::error::{GehiError, Result};
use crate::tile::{Aoi, BBox};
use geo::Intersects;
use geo_types::{Coord, Rect};

/// Projects WGS84 `(lon, lat)` degrees to Web Mercator (`EPSG:3857`) meters `(x, y)`.
pub fn lon_lat_to_epsg3857(lon: f64, lat: f64) -> (f64, f64) {
    let mx = lon * WEB_MERCATOR_HALF_WORLD / 180.0;
    let lat_clamped = lat.clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT);
    let my = lat_clamped.to_radians().tan().asinh() * WEB_MERCATOR_RADIUS;
    (mx, my)
}

/// Inverse-projects Web Mercator (`EPSG:3857`) meters `(mx, my)` to WGS84 `(lon, lat)` degrees.
pub fn epsg3857_to_lon_lat(mx: f64, my: f64) -> (f64, f64) {
    let lon = (mx / WEB_MERCATOR_HALF_WORLD) * 180.0;
    let lat = (my / WEB_MERCATOR_RADIUS).sinh().atan().to_degrees();
    (lon, lat)
}

/// Converts geographic `(lon, lat)` in WGS84 degrees to a Web Mercator [`WaybackTile`] at zoom `z`.
pub fn lon_lat_to_xyz(lon: f64, lat: f64, z: u8) -> Result<WaybackTile> {
    if z > WAYBACK_MAX_ZOOM {
        return Err(GehiError::invalid_input(format!(
            "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
        )));
    }
    if !lon.is_finite() || !lat.is_finite() {
        return Err(GehiError::invalid_input(
            "Longitude and latitude must be finite numbers",
        ));
    }
    if lon.abs() > 180.0 {
        return Err(GehiError::invalid_input(format!(
            "Longitude {lon} out of range [-180, 180]"
        )));
    }
    if lat.abs() > 90.0 {
        return Err(GehiError::invalid_input(format!(
            "Latitude {lat} out of range [-90, 90]"
        )));
    }

    let n = (1u64 << z) as f64;
    let max_idx = ((1u64 << z) - 1) as f64;

    let x = (((lon + 180.0) / 360.0) * n).floor().clamp(0.0, max_idx) as u32;
    let lat_rad = lat
        .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT)
        .to_radians();
    let y = ((1.0 - lat_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n)
        .floor()
        .clamp(0.0, max_idx) as u32;

    Ok(WaybackTile { z, x, y })
}

/// Returns the exact Web Mercator (`EPSG:3857`) bounds `(min_x, min_y, max_x, max_y)` in meters
/// for `tile`.
pub fn xyz_to_epsg3857_bounds(tile: WaybackTile) -> (f64, f64, f64, f64) {
    let n = (1u64 << tile.z) as f64;
    let tile_span = WEB_MERCATOR_WORLD_SPAN / n;
    let min_x = -WEB_MERCATOR_HALF_WORLD + (tile.x as f64) * tile_span;
    let max_x = -WEB_MERCATOR_HALF_WORLD + (tile.x as f64 + 1.0) * tile_span;
    let max_y = WEB_MERCATOR_HALF_WORLD - (tile.y as f64) * tile_span;
    let min_y = WEB_MERCATOR_HALF_WORLD - (tile.y as f64 + 1.0) * tile_span;
    (min_x, min_y, max_x, max_y)
}

/// Returns the WGS84 (`EPSG:4326`) geographic bounding box of `tile`.
pub fn xyz_to_wgs84_bounds(tile: WaybackTile) -> BBox {
    let (min_x, min_y, max_x, max_y) = xyz_to_epsg3857_bounds(tile);
    let (west, south) = epsg3857_to_lon_lat(min_x, min_y);
    let (east, north) = epsg3857_to_lon_lat(max_x, max_y);
    BBox {
        west,
        south,
        east,
        north,
    }
}

/// Enumerates all Web Mercator [`WaybackTile`]s at zoom `z` intersecting `aoi`.
///
/// Ordered north-to-south (`y` ascending), west-to-east (`x` ascending).
pub fn aoi_to_xyz_tiles(aoi: &Aoi, z: u8) -> Result<Vec<WaybackTile>> {
    if z > WAYBACK_MAX_ZOOM {
        return Err(GehiError::invalid_input(format!(
            "Wayback zoom level {z} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
        )));
    }

    let n = (1u64 << z) as f64;
    let max_idx = (1u64 << z) as i64 - 1;

    let mut total_est: u64 = 0;
    let mut ranges = Vec::new();

    for seg in aoi.bounds().split_antimeridian() {
        let x_min = (((seg.west + 180.0) / 360.0) * n)
            .floor()
            .clamp(0.0, max_idx as f64) as i64;
        let x_max = if seg.east > seg.west {
            ((((seg.east + 180.0) / 360.0) * n).ceil() as i64 - 1).clamp(x_min, max_idx)
        } else {
            x_min
        };

        let north_rad = seg
            .north
            .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT)
            .to_radians();
        let south_rad = seg
            .south
            .clamp(-WEB_MERCATOR_MAX_LAT, WEB_MERCATOR_MAX_LAT)
            .to_radians();

        let y_top_f = (1.0 - north_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n;
        let y_bot_f = (1.0 - south_rad.tan().asinh() / std::f64::consts::PI) / 2.0 * n;

        let y_min = y_top_f.floor().clamp(0.0, max_idx as f64) as i64;
        let y_max = if seg.north > seg.south {
            (y_bot_f.ceil() as i64 - 1).clamp(y_min, max_idx)
        } else {
            y_min
        };

        let cols = (x_max - x_min + 1) as u64;
        let rows = (y_max - y_min + 1) as u64;
        total_est = total_est.saturating_add(cols.saturating_mul(rows));
        ranges.push((x_min as u32, x_max as u32, y_min as u32, y_max as u32));
    }

    if total_est > MAX_ENUMERATED_WAYBACK_TILES {
        return Err(GehiError::budget_exceeded(format!(
            "Wayback AOI covers {total_est} tiles at zoom {z}, exceeding safety limit {MAX_ENUMERATED_WAYBACK_TILES}"
        )));
    }

    let mut tiles = Vec::with_capacity((total_est as usize).min(65_536));
    for (x_min, x_max, y_min, y_max) in ranges {
        for y in y_min..=y_max {
            for x in x_min..=x_max {
                let tile = WaybackTile { z, x, y };
                match aoi {
                    Aoi::BBox(_) => tiles.push(tile),
                    Aoi::Geometry { geom, bbox } => {
                        let tb = xyz_to_wgs84_bounds(tile);
                        if bbox.intersects(&tb) {
                            let rect = Rect::new(
                                Coord {
                                    x: tb.west,
                                    y: tb.south,
                                },
                                Coord {
                                    x: tb.east,
                                    y: tb.north,
                                },
                            );
                            if geom.intersects(&rect) {
                                tiles.push(tile);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(tiles)
}
