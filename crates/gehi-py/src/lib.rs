mod client;
mod errors;
mod types;

use std::path::PathBuf;

use gehi_core::vector::read_features as core_read_features;
use gehi_core::{GehiError as CoreGehiError, KeyholeTile, extract_prefix_waves};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};

use crate::client::PyClient;
use crate::errors::{register_exceptions, to_py_err};
use crate::types::{keyhole_tile_to_py, parse_aoi, vector_feature_to_py};

/// Converts geographic `(lon, lat)` in EPSG:4326 degrees to a Keyhole tile dict at `level`.
#[pyfunction]
fn lonlat_to_tile<'py>(
    py: Python<'py>,
    lon: f64,
    lat: f64,
    level: u8,
) -> PyResult<Bound<'py, PyDict>> {
    let tile = KeyholeTile::from_lon_lat(lon, lat, level).map_err(|e| to_py_err(py, e))?;
    keyhole_tile_to_py(py, &tile)
}

/// Parses a rooted Keyhole quadtree path string (e.g. `"0301320302212323"`) into a tile dict.
#[pyfunction]
fn tile_from_path<'py>(py: Python<'py>, path: &str) -> PyResult<Bound<'py, PyDict>> {
    let tile = KeyholeTile::from_path(path).map_err(|e| to_py_err(py, e))?;
    keyhole_tile_to_py(py, &tile)
}

/// Constructs a Keyhole tile dict from `(row, col, level)`.
#[pyfunction]
fn tile_from_row_col<'py>(
    py: Python<'py>,
    row: u32,
    col: u32,
    level: u8,
) -> PyResult<Bound<'py, PyDict>> {
    let tile = KeyholeTile::from_row_col(row, col, level).map_err(|e| to_py_err(py, e))?;
    keyhole_tile_to_py(py, &tile)
}

/// Enumerates all Keyhole tiles at `zoom` intersecting `aoi` (ordered south-to-north, west-to-east).
#[pyfunction]
fn aoi_to_tiles<'py>(
    py: Python<'py>,
    aoi: &Bound<'_, PyAny>,
    zoom: u8,
) -> PyResult<Bound<'py, PyList>> {
    let parsed = parse_aoi(py, aoi)?;
    let tiles = parsed.tiles_for_zoom(zoom).map_err(|e| to_py_err(py, e))?;
    let list = PyList::empty(py);
    for tile in &tiles {
        list.append(keyhole_tile_to_py(py, tile)?)?;
    }
    Ok(list)
}

/// Computes the deduplicated BFS-ordered list of `qp-*` packet prefixes needed to resolve `paths`.
///
/// Accepts an iterable of quadtree path strings (e.g. `"0301320302212323"`) or tile dicts with `"path"`.
#[pyfunction]
fn tiles_to_packet_prefixes(py: Python<'_>, paths: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let mut tiles = Vec::new();
    for item_res in paths.try_iter()? {
        let item = item_res?;
        let path_str: String = if let Ok(s) = item.cast::<PyString>() {
            s.to_cow()?.into_owned()
        } else if let Ok(d) = item.cast::<PyDict>() {
            match d.get_item("path")? {
                Some(v) => v.extract()?,
                None => {
                    return Err(to_py_err(
                        py,
                        CoreGehiError::invalid_input(
                            "Tile dict passed to tiles_to_packet_prefixes is missing 'path' key",
                        ),
                    ));
                }
            }
        } else {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "tiles_to_packet_prefixes expects an iterable of path strings or tile dicts",
                ),
            ));
        };
        let tile = KeyholeTile::from_path(&path_str).map_err(|e| to_py_err(py, e))?;
        tiles.push(tile);
    }

    if tiles.is_empty() {
        return Ok(Vec::new());
    }

    let waves = extract_prefix_waves(&tiles, 0);
    let mut prefixes = Vec::with_capacity(1 + waves.iter().map(Vec::len).sum::<usize>());
    prefixes.push("0".to_owned());
    for wave in waves {
        for prefix_tile in wave {
            prefixes.push(prefix_tile.path);
        }
    }
    Ok(prefixes)
}

/// Reads vector features from `.geojson`, `.json`, `.wkt`, `.kml`, `.kmz`, `.shp`, or `.gpkg`,
/// auto-reprojecting to WGS84 (`EPSG:4326`) and returning a list of feature dicts.
#[pyfunction]
#[pyo3(signature = (path, id_field=None))]
fn read_features<'py>(
    py: Python<'py>,
    path: PathBuf,
    id_field: Option<&str>,
) -> PyResult<Bound<'py, PyList>> {
    let feats = core_read_features(&path, id_field).map_err(|e| to_py_err(py, e))?;
    let list = PyList::empty(py);
    for feat in &feats {
        list.append(vector_feature_to_py(py, feat)?)?;
    }
    Ok(list)
}

#[pymodule]
fn _gehi(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    register_exceptions(py, m)?;
    m.add_class::<PyClient>()?;
    m.add_function(wrap_pyfunction!(lonlat_to_tile, m)?)?;
    m.add_function(wrap_pyfunction!(tile_from_path, m)?)?;
    m.add_function(wrap_pyfunction!(tile_from_row_col, m)?)?;
    m.add_function(wrap_pyfunction!(aoi_to_tiles, m)?)?;
    m.add_function(wrap_pyfunction!(tiles_to_packet_prefixes, m)?)?;
    m.add_function(wrap_pyfunction!(read_features, m)?)?;
    Ok(())
}
