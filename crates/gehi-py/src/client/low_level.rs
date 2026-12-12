use super::PyClient;

use gehi_core::{DownloadOptions, ResolveOptions};
use numpy::PyArray3;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};

use crate::errors::to_py_err;
use crate::types::{
    PyRenderedXyzTile, fetched_tile_to_py, parse_aoi, parse_clear_scope, parse_date,
    parse_match_policy, parse_optional_date, parse_resample_mode, parse_source, py_to_tile_plan,
    quadtree_packet_to_py, raster_buffer_to_py, rendered_xyz_to_py, tile_plan_to_py,
    to_py_via_serde, wayback_raster_buffer_to_py,
};
use gehi_core::GehiError as CoreGehiError;

impl PyClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_tiles_impl<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        max_tiles: Option<usize>,
        max_date_diff_days: Option<u32>,
    ) -> PyResult<Bound<'py, PyList>> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let opts = ResolveOptions {
            target_date,
            match_policy: policy,
            max_date_diff_days,
            fallback_levels,
            max_tiles,
        };

        let engine = self.get_engine(py)?;
        let plans = self.block_on(py, async move {
            engine.resolve_tiles(&parsed_aoi, zoom, &opts).await
        })?;

        let out = PyList::empty(py);
        for plan in &plans {
            out.append(tile_plan_to_py(py, plan)?)?;
        }
        Ok(out)
    }

    pub(super) fn fetch_tiles_impl<'py>(
        &self,
        py: Python<'py>,
        plans: &Bound<'_, PyAny>,
        decode: bool,
    ) -> PyResult<Bound<'py, PyList>> {
        let mut parsed_plans = Vec::new();
        for item in plans.try_iter()? {
            parsed_plans.push(py_to_tile_plan(py, &item?)?);
        }

        let engine = self.get_engine(py)?;
        let fetched = self.block_on(py, async move {
            engine.fetch_tiles(&parsed_plans, decode).await
        })?;

        let out = PyList::empty(py);
        for item in fetched {
            out.append(fetched_tile_to_py(py, item)?)?;
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn read_array_impl<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        alpha: bool,
        clip_aoi: bool,
        max_tiles: Option<usize>,
        resample_mode: &str,
        max_date_diff_days: Option<u32>,
        force_no_limit: bool,
        max_raster_mb: Option<u64>,
        source: &str,
    ) -> PyResult<(Bound<'py, PyArray3<u8>>, Bound<'py, PyDict>)> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let src = parse_source(py, source)?;

        match src {
            gehi_core::provider::ImagerySource::Wayback => {
                let wb = self.get_wayback(py)?;
                let eng_cfg = self.get_engine(py)?.config().clone();
                let max_bytes = max_raster_mb
                    .map(|mb| mb.saturating_mul(1024 * 1024))
                    .unwrap_or(eng_cfg.max_raster_bytes);
                let eff_max_tiles = if force_no_limit {
                    None
                } else {
                    max_tiles.or(eng_cfg.default_max_tiles)
                };
                if let Some(limit) = eff_max_tiles
                    && limit > 0
                {
                    let tiles = gehi_core::provider::aoi_to_xyz_tiles(&parsed_aoi, zoom)
                        .map_err(|e| to_py_err(py, e))?;
                    if tiles.len() > limit {
                        return Err(to_py_err(
                            py,
                            CoreGehiError::budget_exceeded(format!(
                                "Wayback read_array requires {} tiles at zoom {zoom}, exceeding max_tiles ({limit})",
                                tiles.len()
                            )),
                        ));
                    }
                }
                let buf = self.block_on(py, async move {
                    let releases = wb.fetch_releases(false).await?;
                    let rel = super::select_wayback_release(
                        &releases,
                        target_date,
                        policy,
                        max_date_diff_days,
                    )?
                    .clone();
                    wb.read_array(&parsed_aoi, zoom, &rel, alpha, clip_aoi, max_bytes)
                        .await
                })?;
                wayback_raster_buffer_to_py(py, buf)
            }
            gehi_core::provider::ImagerySource::Google => {
                let resample = parse_resample_mode(py, resample_mode)?;
                let opts = DownloadOptions {
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                    fallback_levels,
                    resample_mode: resample,
                    alpha,
                    clip_to_aoi: clip_aoi,
                    max_tiles,
                    force_no_limit,
                    max_raster_bytes: max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
                    ..DownloadOptions::default()
                };

                let engine = self.get_engine(py)?;
                let buf = self.block_on(py, async move {
                    engine.fetch_raster_buffer(&parsed_aoi, zoom, &opts).await
                })?;
                raster_buffer_to_py(py, buf)
            }
            gehi_core::provider::ImagerySource::All => Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "read_array() requires a single source ('google' or 'wayback'), not 'all'",
                ),
            )),
        }
    }

    pub(super) fn render_xyz_tile_impl<'py>(
        &self,
        py: Python<'py>,
        date: &Bound<'_, PyAny>,
        z: u8,
        x: u32,
        y: u32,
        match_policy: &str,
    ) -> PyResult<PyRenderedXyzTile<'py>> {
        let target_date = parse_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;

        let engine = self.get_engine(py)?;
        let rendered = self.block_on(py, async move {
            engine.render_xyz_tile(target_date, z, x, y, policy).await
        })?;
        rendered_xyz_to_py(py, rendered)
    }

    pub(super) fn dbroot_info_impl<'py>(
        &self,
        py: Python<'py>,
        force_refresh: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let info = self.block_on(py, async move { engine.dbroot_info(force_refresh).await })?;
        to_py_via_serde(py, &info)
    }

    pub(super) fn provider_copyright_impl(
        &self,
        py: Python<'_>,
        provider_id: u32,
    ) -> PyResult<Option<String>> {
        let engine = self.get_engine(py)?;
        Ok(engine.provider_copyright(provider_id))
    }

    pub(super) fn get_packet_impl<'py>(
        &self,
        py: Python<'py>,
        prefix: &str,
        epoch: u32,
    ) -> PyResult<Bound<'py, PyDict>> {
        let prefix_owned = prefix.to_owned();
        let engine = self.get_engine(py)?;
        let pkt = self.block_on(
            py,
            async move { engine.get_packet(&prefix_owned, epoch).await },
        )?;
        quadtree_packet_to_py(py, &pkt)
    }

    pub(super) fn fetch_raw_tile_impl<'py>(
        &self,
        py: Python<'py>,
        path: &str,
        epoch: u32,
        date: Option<&Bound<'_, PyAny>>,
        is_default_layer: bool,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let path_owned = path.to_owned();
        let packed_date = parse_optional_date(py, date)?;
        let engine = self.get_engine(py)?;
        let bytes = self.block_on(py, async move {
            engine
                .fetch_raw_tile(&path_owned, epoch, packed_date, is_default_layer)
                .await
        })?;
        Ok(PyBytes::new(py, &bytes))
    }

    pub(super) fn metrics_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let m = engine.metrics();
        to_py_via_serde(py, &m)
    }

    pub(super) fn cache_stats_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let stats = self.block_on(py, async move { engine.cache_stats().await })?;
        to_py_via_serde(py, &stats)
    }

    pub(super) fn cache_prune_impl<'py>(
        &self,
        py: Python<'py>,
        max_bytes: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let report = self.block_on(py, async move { engine.cache_prune(max_bytes).await })?;
        to_py_via_serde(py, &report)
    }

    pub(super) fn cache_clear_impl(&self, py: Python<'_>, scope: &str) -> PyResult<()> {
        let clear_scope = parse_clear_scope(py, scope)?;
        let engine = self.get_engine(py)?;
        self.block_on(py, async move { engine.cache_clear(clear_scope).await })
    }

    pub(super) fn flush_impl(&self, py: Python<'_>) -> PyResult<()> {
        let engine = self.get_engine(py)?;
        self.block_on(py, async move { engine.flush().await })
    }
}
