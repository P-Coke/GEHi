use super::PyClient;

use gehi_core::provider::{WAYBACK_MAX_ZOOM, WaybackTile, WaybackTileQuery};
use gehi_core::raster::xyz_tile_bounds;
use gehi_core::{
    DateMatchPolicy, DownloadOptions, ResolveOptions, XyzOutputFormat, XyzRenderOptions,
};
use numpy::PyArray3;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};

use crate::errors::to_py_err;
use crate::types::{
    PyRenderedXyzTile, encoded_xyz_meta_to_py, encoded_xyz_to_py, fetched_tile_to_py, parse_aoi,
    parse_clear_scope, parse_match_policy, parse_optional_date, parse_resample_mode, parse_source,
    py_to_tile_plan, quadtree_packet_to_py, raster_buffer_to_py, rendered_xyz_to_py,
    tile_plan_to_py, to_py_via_serde, wayback_raster_buffer_to_py,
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_xyz_tile_impl<'py>(
        &self,
        py: Python<'py>,
        date: Option<&Bound<'_, PyAny>>,
        z: u8,
        x: u32,
        y: u32,
        match_policy: &str,
        fallback_levels: u8,
        max_date_diff_days: Option<u32>,
        lock_zoom: Option<u8>,
        zoom_offset: i8,
        default_fallback: Option<bool>,
        default_layer_only: bool,
        provider_include: Vec<String>,
        provider_exclude: Vec<String>,
        tile_size: u32,
        output_format: &str,
        jpeg_quality: u8,
        source: &str,
    ) -> PyResult<PyRenderedXyzTile<'py>> {
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let fmt = XyzOutputFormat::parse_str(output_format).map_err(|e| to_py_err(py, e))?;
        let src = parse_source(py, source)?;
        let allow_default = default_fallback.unwrap_or(policy != DateMatchPolicy::Exact);

        match src {
            gehi_core::provider::ImagerySource::Google => {
                // Fast backwards-compatible path for legacy 5-arg PNG calls.
                if let Some(d) = target_date
                    && tile_size == 256
                    && fmt == XyzOutputFormat::Png
                    && fallback_levels == 0
                    && max_date_diff_days.is_none()
                    && lock_zoom.is_none()
                    && zoom_offset == 0
                    && default_fallback.is_none()
                    && !default_layer_only
                    && provider_include.is_empty()
                    && provider_exclude.is_empty()
                {
                    let engine = self.get_engine(py)?;
                    let rendered = self.block_on(py, async move {
                        engine.render_xyz_tile(d, z, x, y, policy).await
                    })?;
                    return rendered_xyz_to_py(py, rendered);
                }

                let opts = XyzRenderOptions {
                    target_date,
                    match_policy: policy,
                    fallback_levels: fallback_levels.min(8),
                    max_date_diff_days,
                    source_zoom_override: lock_zoom,
                    zoom_offset: zoom_offset.clamp(-4, 2),
                    allow_default_layer_fallback: allow_default,
                    default_layer_only,
                    provider_include,
                    provider_exclude,
                    output_format: fmt,
                    jpeg_quality: jpeg_quality.clamp(40, 100),
                    tile_size,
                };
                let engine = self.get_engine(py)?;
                let encoded = self.block_on(py, async move {
                    engine.render_xyz_tile_with_options(z, x, y, &opts).await
                })?;
                let bounds = xyz_tile_bounds(z, x, y).map_err(|e| to_py_err(py, e))?;
                encoded_xyz_to_py(py, encoded, z, x, y, bounds)
            }
            gehi_core::provider::ImagerySource::Wayback => {
                let wb = self.get_wayback(py)?;
                let query = WaybackTileQuery {
                    release_num: None,
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                };
                let encoded = self.block_on(py, async move {
                    wb.fetch_xyz_tile_with_query(
                        &query,
                        WaybackTile { z, x, y },
                        tile_size,
                        fmt,
                        jpeg_quality.clamp(40, 100),
                    )
                    .await
                })?;
                let bounds = xyz_tile_bounds(z, x, y).map_err(|e| to_py_err(py, e))?;
                encoded_xyz_to_py(py, encoded, z, x, y, bounds)
            }
            gehi_core::provider::ImagerySource::All => Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "render_xyz_tile() requires a single source ('google' or 'wayback'), not 'all'",
                ),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn identify_point_impl<'py>(
        &self,
        py: Python<'py>,
        lon: f64,
        lat: f64,
        zoom: u8,
        date: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        max_date_diff_days: Option<u32>,
        lock_zoom: Option<u8>,
        zoom_offset: i8,
        default_fallback: Option<bool>,
        default_layer_only: bool,
        provider_include: Vec<String>,
        provider_exclude: Vec<String>,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let src = parse_source(py, source)?;
        let allow_default = default_fallback.unwrap_or(policy != DateMatchPolicy::Exact);

        let report = match src {
            gehi_core::provider::ImagerySource::Google => {
                let opts = XyzRenderOptions {
                    target_date,
                    match_policy: policy,
                    fallback_levels: fallback_levels.min(8),
                    max_date_diff_days,
                    source_zoom_override: lock_zoom,
                    zoom_offset: zoom_offset.clamp(-4, 2),
                    allow_default_layer_fallback: allow_default,
                    default_layer_only,
                    provider_include,
                    provider_exclude,
                    ..XyzRenderOptions::default()
                };
                let engine = self.get_engine(py)?;
                self.block_on(py, async move {
                    engine.identify_point_tile(lon, lat, zoom, &opts).await
                })?
            }
            gehi_core::provider::ImagerySource::Wayback => {
                let wb = self.get_wayback(py)?;
                let eff_z = lock_zoom.unwrap_or(zoom).min(WAYBACK_MAX_ZOOM);
                let query = WaybackTileQuery {
                    release_num: None,
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                };
                self.block_on(py, async move {
                    wb.identify_point_with_query(lon, lat, eff_z, &query).await
                })?
            }
            gehi_core::provider::ImagerySource::All => {
                return Err(to_py_err(
                    py,
                    CoreGehiError::invalid_input(
                        "identify_point() requires a single source ('google' or 'wayback'), not 'all'",
                    ),
                ));
            }
        };
        to_py_via_serde(py, &report)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn inspect_viewport_impl<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        max_date_diff_days: Option<u32>,
        lock_zoom: Option<u8>,
        zoom_offset: i8,
        default_fallback: Option<bool>,
        default_layer_only: bool,
        provider_include: Vec<String>,
        provider_exclude: Vec<String>,
        max_tiles: Option<usize>,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let src = parse_source(py, source)?;
        let allow_default = default_fallback.unwrap_or(policy != DateMatchPolicy::Exact);

        let grid = match src {
            gehi_core::provider::ImagerySource::Google => {
                let opts = XyzRenderOptions {
                    target_date,
                    match_policy: policy,
                    fallback_levels: fallback_levels.min(8),
                    max_date_diff_days,
                    source_zoom_override: lock_zoom,
                    zoom_offset: zoom_offset.clamp(-4, 2),
                    allow_default_layer_fallback: allow_default,
                    default_layer_only,
                    provider_include,
                    provider_exclude,
                    ..XyzRenderOptions::default()
                };
                let engine = self.get_engine(py)?;
                self.block_on(py, async move {
                    engine
                        .inspect_viewport_tiles(&parsed_aoi, zoom, &opts, max_tiles)
                        .await
                })?
            }
            gehi_core::provider::ImagerySource::Wayback => {
                let wb = self.get_wayback(py)?;
                let eff_z = lock_zoom.unwrap_or(zoom).min(WAYBACK_MAX_ZOOM);
                let query = WaybackTileQuery {
                    release_num: None,
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                };
                self.block_on(py, async move {
                    wb.inspect_viewport_with_query(&parsed_aoi, eff_z, &query, max_tiles)
                        .await
                })?
            }
            gehi_core::provider::ImagerySource::All => {
                return Err(to_py_err(
                    py,
                    CoreGehiError::invalid_input(
                        "inspect_viewport() requires a single source ('google' or 'wayback'), not 'all'",
                    ),
                ));
            }
        };
        to_py_via_serde(py, &grid)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_point_patch_impl<'py>(
        &self,
        py: Python<'py>,
        lon: f64,
        lat: f64,
        zoom: u8,
        size: u32,
        date: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        max_date_diff_days: Option<u32>,
        lock_zoom: Option<u8>,
        zoom_offset: i8,
        default_fallback: Option<bool>,
        default_layer_only: bool,
        provider_include: Vec<String>,
        provider_exclude: Vec<String>,
        output_format: &str,
        jpeg_quality: u8,
        source: &str,
    ) -> PyResult<(Bound<'py, PyBytes>, Bound<'py, PyDict>)> {
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let fmt = XyzOutputFormat::parse_str(output_format).map_err(|e| to_py_err(py, e))?;
        let src = parse_source(py, source)?;
        let eff_size = size.clamp(64, 512);
        let eff_quality = jpeg_quality.clamp(40, 100);
        let allow_default = default_fallback.unwrap_or(policy != DateMatchPolicy::Exact);

        let encoded = match src {
            gehi_core::provider::ImagerySource::Google => {
                let opts = XyzRenderOptions {
                    target_date,
                    match_policy: policy,
                    fallback_levels: fallback_levels.min(8),
                    max_date_diff_days,
                    source_zoom_override: lock_zoom,
                    zoom_offset: zoom_offset.clamp(-4, 2),
                    allow_default_layer_fallback: allow_default,
                    default_layer_only,
                    provider_include,
                    provider_exclude,
                    output_format: fmt,
                    jpeg_quality: eff_quality,
                    tile_size: 256,
                };
                let engine = self.get_engine(py)?;
                self.block_on(py, async move {
                    engine
                        .render_point_patch(lon, lat, zoom, eff_size, &opts)
                        .await
                })?
            }
            gehi_core::provider::ImagerySource::Wayback => {
                let wb = self.get_wayback(py)?;
                let eff_z = lock_zoom.unwrap_or(zoom).min(WAYBACK_MAX_ZOOM);
                let query = WaybackTileQuery {
                    release_num: None,
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                };
                self.block_on(py, async move {
                    wb.render_point_patch_with_query(
                        (lon, lat),
                        eff_z,
                        eff_size,
                        &query,
                        fmt,
                        eff_quality,
                    )
                    .await
                })?
            }
            gehi_core::provider::ImagerySource::All => {
                return Err(to_py_err(
                    py,
                    CoreGehiError::invalid_input(
                        "render_point_patch() requires a single source ('google' or 'wayback'), not 'all'",
                    ),
                ));
            }
        };

        let bytes = PyBytes::new(py, &encoded.bytes);
        let meta = encoded_xyz_meta_to_py(py, &encoded)?;
        Ok((bytes, meta))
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
