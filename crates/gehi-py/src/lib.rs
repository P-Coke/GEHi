mod client;
mod errors;
mod types;

use std::path::PathBuf;

use gehi_core::export::{
    StacItemInput, write_stac_collection as core_write_stac_collection,
    write_stac_item as core_write_stac_item,
};
use gehi_core::vector::read_features as core_read_features;
use gehi_core::{GehiError as CoreGehiError, KeyholeTile, extract_prefix_waves};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};

use crate::client::PyClient;
use crate::errors::{register_exceptions, to_py_err};
use crate::types::{keyhole_tile_to_py, parse_aoi, to_py_via_serde, vector_feature_to_py};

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

fn parse_stac_item_from_py(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<StacItemInput> {
    if let Ok(path) = obj.extract::<PathBuf>() {
        return StacItemInput::from_geotiff_path(None, &path, "gehi", None, false)
            .map_err(|e| to_py_err(py, e));
    }
    if let Ok(d) = obj.cast::<PyDict>() {
        let asset_path: PathBuf = d
            .get_item("out_path")?
            .or(d.get_item("path")?)
            .or(d.get_item("asset_path")?)
            .ok_or_else(|| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(
                        "STAC item dict missing 'out_path', 'path', or 'asset_path'",
                    ),
                )
            })?
            .extract()?;
        let id: Option<String> = match d.get_item("id")? {
            Some(v) if !v.is_none() => Some(v.extract()?),
            _ => None,
        };
        let source: String = match d.get_item("source")? {
            Some(v) if !v.is_none() => v.extract()?,
            _ => "google_earth".to_owned(),
        };
        let datetime: Option<String> = if let Some(v) = d.get_item("datetime")?
            && !v.is_none()
        {
            Some(v.extract()?)
        } else if let Some(v) = d.get_item("release_date")?
            && !v.is_none()
        {
            if let Ok(s) = v.extract::<String>() {
                Some(s)
            } else if let Ok(raw) = v.extract::<u32>() {
                gehi_core::PackedDate::from_packed(raw)
                    .ok()
                    .map(|pd| pd.to_iso())
            } else {
                None
            }
        } else if let Some(v) = d.get_item("actual_dates")?
            && let Ok(dates) = v.extract::<Vec<String>>()
        {
            dates.last().cloned()
        } else {
            None
        };
        let is_cog: bool = match d.get_item("is_cog")? {
            Some(v) if !v.is_none() => v.extract()?,
            _ => d.get_item("cog")?.is_some_and(|v| !v.is_none()),
        };
        let mut item = StacItemInput::from_geotiff_path(id, &asset_path, source, datetime, is_cog)
            .map_err(|e| to_py_err(py, e))?;
        if let Some(v) = d.get_item("preview_png_path")?
            && !v.is_none()
        {
            item.thumbnail_path = Some(v.extract()?);
        }
        if let Some(v) = d.get_item("effective_compression")?
            && !v.is_none()
        {
            item.effective_compression = Some(v.extract()?);
        }
        if let Some(v) = d.get_item("exact_date_ratio")?
            && !v.is_none()
        {
            item.exact_date_ratio = Some(v.extract()?);
        }
        if let Some(v) = d.get_item("zoom")?
            && !v.is_none()
        {
            item.zoom = Some(v.extract()?);
        }
        if let Some(v) = d.get_item("release_num")?
            && !v.is_none()
        {
            item.release_num = Some(v.extract()?);
        }
        return Ok(item);
    }
    Err(to_py_err(
        py,
        CoreGehiError::invalid_input(
            "export_stac expects a GeoTIFF path, a download report dict, or a list of them",
        ),
    ))
}

/// Exports one GeoTIFF/report as a STAC 1.0.0 Item JSON file (`out_path`), or a list of
/// GeoTIFFs/reports as a STAC 1.0.0 Collection directory (`out_path/collection.json` + `items/*.json`).
#[pyfunction]
#[pyo3(signature = (
    items,
    out_path,
    collection_id="gehi-collection",
    title="GEHi Imagery Collection",
    description="STAC 1.0.0 collection exported by GEHi",
    overwrite=false,
))]
fn export_stac<'py>(
    py: Python<'py>,
    items: &Bound<'_, PyAny>,
    out_path: PathBuf,
    collection_id: &str,
    title: &str,
    description: &str,
    overwrite: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let is_single = items.cast::<PyDict>().is_ok()
        || items.cast::<PyString>().is_ok()
        || items.extract::<PathBuf>().is_ok();

    if is_single {
        let item = parse_stac_item_from_py(py, items)?;
        let rep =
            core_write_stac_item(&item, &out_path, overwrite).map_err(|e| to_py_err(py, e))?;
        return to_py_via_serde(py, &rep);
    }

    let mut parsed_items = Vec::new();
    for entry_res in items.try_iter()? {
        let entry = entry_res?;
        parsed_items.push(parse_stac_item_from_py(py, &entry)?);
    }
    let rep = core_write_stac_collection(
        collection_id,
        title,
        description,
        &parsed_items,
        &out_path,
        overwrite,
    )
    .map_err(|e| to_py_err(py, e))?;
    to_py_via_serde(py, &rep)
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
    m.add_function(wrap_pyfunction!(export_stac, m)?)?;
    Ok(())
}
