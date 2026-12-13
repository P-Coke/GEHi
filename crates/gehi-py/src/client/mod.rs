mod download;
mod low_level;
mod query;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use gehi_core::provider::WaybackClient;
use gehi_core::{
    CacheConfig, EgressConfig, EgressPoolConfig, EngineConfig, GehiEngine,
    GehiError as CoreGehiError,
};
use numpy::PyArray3;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use tokio::runtime::Runtime;

use crate::errors::to_py_err;
use crate::types::{PyRenderedXyzTile, parse_cache_mode};

#[pyclass(name = "Client")]
pub struct PyClient {
    runtime: Arc<Runtime>,
    engine: RwLock<Option<Arc<GehiEngine>>>,
    wayback: RwLock<Option<Arc<WaybackClient>>>,
    wayback_config_url: Option<String>,
    wayback_tilemap_base_url: Option<String>,
}

impl PyClient {
    pub(super) fn get_engine(&self, py: Python<'_>) -> PyResult<Arc<GehiEngine>> {
        let guard = self
            .engine
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.as_ref().map(Arc::clone).ok_or_else(|| {
            to_py_err(
                py,
                CoreGehiError::invalid_input("Client has been closed").with_hint(
                    "Create a new Client instance or avoid using it after close() / exiting the 'with' block.",
                ),
            )
        })
    }

    pub(super) fn get_wayback(&self, py: Python<'_>) -> PyResult<Arc<WaybackClient>> {
        {
            let guard = self
                .wayback
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(wb) = guard.as_ref() {
                return Ok(Arc::clone(wb));
            }
        }

        // Reuse GehiEngine's shared EgressPool (BBR/AIMD state & HTTP/2 connections) and
        // CacheManager (single SQLite WAL writer thread + shared L1 caches).
        let engine = self.get_engine(py)?;
        let egress = engine.egress_pool();
        let cache = engine.cache_manager();
        let client = match (
            self.wayback_config_url.clone(),
            self.wayback_tilemap_base_url.clone(),
        ) {
            (Some(c_url), Some(t_url)) => {
                WaybackClient::with_base_urls(egress, cache, c_url, t_url)
            }
            (Some(c_url), None) => WaybackClient::with_base_urls(
                egress,
                cache,
                c_url,
                gehi_core::provider::WAYBACK_TILEMAP_BASE_URL,
            ),
            (None, Some(t_url)) => WaybackClient::with_base_urls(
                egress,
                cache,
                gehi_core::provider::WAYBACK_CONFIG_URL,
                t_url,
            ),
            (None, None) => WaybackClient::new(egress, cache),
        };
        let wb = Arc::new(client);

        let mut guard = self
            .wayback
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        *guard = Some(Arc::clone(&wb));
        Ok(wb)
    }

    /// Runs an async future on the Tokio runtime with GIL released, polling `py.check_signals()`
    /// every 100ms to support Ctrl+C cancellation even when `progress_cb=None`, and preserving
    /// any original Python exception raised by `progress_cb` or signal handlers.
    pub(super) fn block_on_cancellable<F, T>(
        &self,
        py: Python<'_>,
        cancel: Arc<AtomicBool>,
        callback_err: Arc<Mutex<Option<PyErr>>>,
        fut: F,
    ) -> PyResult<T>
    where
        F: std::future::Future<Output = gehi_core::Result<T>> + Send,
        T: Send,
    {
        let rt = Arc::clone(&self.runtime);
        let cancel_poll = Arc::clone(&cancel);
        let err_poll = Arc::clone(&callback_err);

        let res = py.detach(move || {
            rt.block_on(async move {
                let poller = tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_millis(100));
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    interval.tick().await;
                    loop {
                        interval.tick().await;
                        if cancel_poll.load(Ordering::Relaxed) {
                            break;
                        }
                        let sig = Python::attach(|py| py.check_signals().err());
                        if let Some(py_err) = sig {
                            if let Ok(mut slot) = err_poll.lock()
                                && slot.is_none()
                            {
                                *slot = Some(py_err);
                            }
                            cancel_poll.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                });
                let outcome = fut.await;
                poller.abort();
                outcome
            })
        });

        if let Ok(mut slot) = callback_err.lock()
            && let Some(py_err) = slot.take()
        {
            return Err(py_err);
        }
        py.check_signals()?;
        res.map_err(|e| to_py_err(py, e))
    }

    pub(super) fn block_on<F, T>(&self, py: Python<'_>, fut: F) -> PyResult<T>
    where
        F: std::future::Future<Output = gehi_core::Result<T>> + Send,
        T: Send,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let callback_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
        self.block_on_cancellable(py, cancel, callback_err, fut)
    }
}

pub(super) use gehi_core::export::sanitize_gpkg_table_name as sanitize_layer_name;
pub(super) use gehi_core::provider::select_wayback_release;

#[pymethods]
impl PyClient {
    #[new]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        cache_dir=None,
        cache_mode="meta",
        proxies=None,
        proxy_file=None,
        include_direct=false,
        direct=None,
        connections=8,
        min_concurrency=16,
        initial_concurrency=48,
        max_concurrency=512,
        max_cache_gb=10.0,
        timeout_secs=30.0,
        l1_packet_mb=128,
        l1_tile_mb=64,
        dbroot_ttl_secs=21600,
        default_max_tiles=5000,
        max_raster_mb=512,
        max_retries=3,
        max_rps=None,
        disable_system_proxy=false,
        gdalwarp_bin=None,
        allow_custom_hosts=false,
        base_url_override=None,
        wayback_config_url=None,
        wayback_tilemap_base_url=None,
    ))]
    fn new(
        py: Python<'_>,
        cache_dir: Option<PathBuf>,
        cache_mode: &str,
        proxies: Option<Vec<String>>,
        proxy_file: Option<PathBuf>,
        include_direct: bool,
        direct: Option<bool>,
        connections: usize,
        min_concurrency: usize,
        initial_concurrency: usize,
        max_concurrency: usize,
        max_cache_gb: f64,
        timeout_secs: f64,
        l1_packet_mb: u64,
        l1_tile_mb: u64,
        dbroot_ttl_secs: u64,
        default_max_tiles: Option<usize>,
        max_raster_mb: u64,
        max_retries: usize,
        max_rps: Option<f64>,
        disable_system_proxy: bool,
        gdalwarp_bin: Option<PathBuf>,
        allow_custom_hosts: bool,
        base_url_override: Option<String>,
        wayback_config_url: Option<String>,
        wayback_tilemap_base_url: Option<String>,
    ) -> PyResult<Self> {
        if connections == 0 {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("connections must be >= 1"),
            ));
        }
        if min_concurrency == 0 || initial_concurrency == 0 || max_concurrency < min_concurrency {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "Invalid concurrency bounds: require 1 <= min_concurrency <= max_concurrency and initial_concurrency >= 1",
                ),
            ));
        }
        if !max_cache_gb.is_finite() || max_cache_gb < 0.0 {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("max_cache_gb must be a finite non-negative number"),
            ));
        }
        if !timeout_secs.is_finite() || timeout_secs <= 0.0 {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("timeout_secs must be a finite positive number"),
            ));
        }
        if max_raster_mb == 0 {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("max_raster_mb must be >= 1"),
            ));
        }
        if let Some(rps) = max_rps
            && (!rps.is_finite() || rps <= 0.0)
        {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("max_rps must be a finite positive float or None"),
            ));
        }
        if (wayback_config_url.is_some() || wayback_tilemap_base_url.is_some())
            && !allow_custom_hosts
        {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "wayback_config_url / wayback_tilemap_base_url require allow_custom_hosts=True",
                ),
            ));
        }

        let mode = parse_cache_mode(py, cache_mode)?;
        let mut cache_cfg = CacheConfig::default();
        if let Some(dir) = cache_dir {
            cache_cfg.dir = dir;
        }
        cache_cfg.mode = mode;
        cache_cfg.l1_packet_mb = l1_packet_mb;
        cache_cfg.l1_tile_mb = l1_tile_mb;
        cache_cfg.max_tile_cache_bytes = (max_cache_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        cache_cfg.dbroot_ttl_secs = dbroot_ttl_secs;

        let mut egresses: Vec<EgressConfig> = Vec::new();
        let mut file_include_direct = false;

        if let Some(pf) = proxy_file {
            let pool = EgressPoolConfig::from_proxy_file(&pf).map_err(|e| to_py_err(py, e))?;
            file_include_direct = pool.include_direct;
            for mut e in pool.egresses {
                if e.max_rps.is_none() {
                    e.max_rps = max_rps;
                }
                egresses.push(e);
            }
        }

        let proxy_list = proxies.unwrap_or_default();
        for (idx, proxy_url) in proxy_list.into_iter().enumerate() {
            egresses.push(EgressConfig {
                name: format!("proxy-{}", egresses.len() + idx + 1),
                proxy_url: Some(proxy_url),
                connections,
                min_concurrency,
                initial_concurrency,
                max_concurrency,
                max_rps,
            });
        }

        let has_proxies = !egresses.is_empty();
        let want_direct = match direct {
            Some(d) => d,
            None => !has_proxies || include_direct || file_include_direct,
        };
        let has_direct_already = egresses.iter().any(|e| e.proxy_url.is_none());

        if want_direct && !has_direct_already {
            egresses.insert(
                0,
                EgressConfig {
                    name: "direct".to_owned(),
                    proxy_url: None,
                    connections,
                    min_concurrency,
                    initial_concurrency,
                    max_concurrency,
                    max_rps,
                },
            );
        }

        if egresses.is_empty() {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "At least one egress must be enabled (pass include_direct=True, direct=True, proxies, or proxy_file)",
                ),
            ));
        }

        let effective_disable_system_proxy = disable_system_proxy
            || base_url_override.is_some()
            || wayback_config_url.is_some()
            || wayback_tilemap_base_url.is_some();

        let cfg = EngineConfig {
            cache: cache_cfg,
            egresses,
            timeout_secs: timeout_secs.ceil().max(1.0) as u64,
            max_retries,
            default_max_tiles,
            max_raster_bytes: max_raster_mb.saturating_mul(1024 * 1024),
            gdalwarp_bin,
            allow_custom_hosts,
            base_url_override,
            disable_system_proxy: effective_disable_system_proxy,
            ..EngineConfig::default()
        };

        let init_res = py.detach(
            move || -> gehi_core::Result<(Arc<Runtime>, Arc<GehiEngine>)> {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("gehi-py-worker")
                    .build()
                    .map_err(|e| {
                        CoreGehiError::io(format!("Failed to initialize Tokio runtime: {e}"))
                    })?;
                let _guard = rt.enter();
                let engine = GehiEngine::new(cfg)?;
                Ok((Arc::new(rt), Arc::new(engine)))
            },
        );

        let (runtime, engine) = init_res.map_err(|e| to_py_err(py, e))?;
        Ok(Self {
            runtime,
            engine: RwLock::new(Some(engine)),
            wayback: RwLock::new(None),
            wayback_config_url,
            wayback_tilemap_base_url,
        })
    }

    fn __repr__(&self) -> String {
        let guard = self
            .engine
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some(engine) => {
                let cfg = engine.config();
                format!(
                    "Client(cache_mode={:?}, cache_dir={:?}, egresses={}, disable_system_proxy={})",
                    cfg.cache.mode,
                    cfg.cache.dir,
                    cfg.egresses.len(),
                    cfg.disable_system_proxy
                )
            }
            None => "Client(closed=True)".to_owned(),
        }
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        self.close(py)?;
        Ok(false)
    }

    /// Flushes pending cache writes and closes underlying SQLite/HTTP resources immediately.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        {
            let mut wb_guard = self
                .wayback
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            wb_guard.take();
        }
        let engine_opt = {
            let mut guard = self
                .engine
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(engine) = engine_opt {
            let rt = Arc::clone(&self.runtime);
            let res = py.detach(move || {
                let flush_res = rt.block_on(engine.flush());
                drop(engine);
                flush_res
            });
            res.map_err(|e| to_py_err(py, e))?;
        }
        Ok(())
    }

    /// Checks upstream connectivity (`dbRoot.v5`), cache health, egress pool, and `gdalwarp`.
    fn doctor<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.doctor_impl(py)
    }

    /// Queries available historical imagery dates for `(lon, lat)` across `min_zoom..=max_zoom`.
    /// Supports `source="google" | "wayback" | "all"`.
    #[pyo3(signature = (lon, lat, min_zoom, max_zoom=None, fallback_levels=0, source="google"))]
    #[allow(clippy::too_many_arguments)]
    fn query_point<'py>(
        &self,
        py: Python<'py>,
        lon: f64,
        lat: f64,
        min_zoom: u8,
        max_zoom: Option<u8>,
        fallback_levels: u8,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.query_point_impl(py, lon, lat, min_zoom, max_zoom, fallback_levels, source)
    }

    /// Queries available historical imagery dates and coverage ratios across an AOI at `zoom`.
    /// Supports `source="google" | "wayback" | "all"`.
    #[pyo3(signature = (
        aoi,
        zoom,
        date_from=None,
        date_to=None,
        min_coverage=0.0,
        include_geojson=false,
        fallback_levels=0,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn query_availability<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date_from: Option<&Bound<'_, PyAny>>,
        date_to: Option<&Bound<'_, PyAny>>,
        min_coverage: f64,
        include_geojson: bool,
        fallback_levels: u8,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.query_availability_impl(
            py,
            aoi,
            zoom,
            date_from,
            date_to,
            min_coverage,
            include_geojson,
            fallback_levels,
            source,
        )
    }

    /// Queries multi-feature historical imagery catalog in ONE joint BFS `qp-*` packet pass,
    /// optionally writing a long-format `catalog.csv` and wide `coverage_matrix.csv`.
    #[pyo3(signature = (
        features,
        zoom,
        source="google",
        date_from=None,
        date_to=None,
        min_coverage=0.0,
        provider_include=None,
        provider_exclude=None,
        fallback_levels=0,
        max_tiles=None,
        force_no_limit=false,
        id_field=None,
        out_csv=None,
        out_matrix=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn query_catalog<'py>(
        &self,
        py: Python<'py>,
        features: &Bound<'_, PyAny>,
        zoom: u8,
        source: &str,
        date_from: Option<&Bound<'_, PyAny>>,
        date_to: Option<&Bound<'_, PyAny>>,
        min_coverage: f64,
        provider_include: Option<Vec<String>>,
        provider_exclude: Option<Vec<String>>,
        fallback_levels: u8,
        max_tiles: Option<usize>,
        force_no_limit: bool,
        id_field: Option<&str>,
        out_csv: Option<PathBuf>,
        out_matrix: Option<PathBuf>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.query_catalog_impl(
            py,
            features,
            zoom,
            source,
            date_from,
            date_to,
            min_coverage,
            provider_include,
            provider_exclude,
            fallback_levels,
            max_tiles,
            force_no_limit,
            id_field,
            out_csv,
            out_matrix,
        )
    }

    /// Compiles declarative selection rules against a `CatalogReport` dict (with `features=...`)
    /// or directly against `features` (running `query_catalog` at `zoom` automatically), returning
    /// a list of `BatchTaskSpec` dicts ready for `client.download_batch(...)`.
    #[pyo3(signature = (
        catalog_or_features,
        rules,
        zoom=None,
        out_dir=PathBuf::from("."),
        features=None,
        match_policy="on_or_before",
        fallback_levels=0,
        compression="jpeg_passthrough",
        jpeg_quality=85,
        alpha=false,
        clip_aoi=false,
        target_crs=None,
        max_tiles=None,
        overwrite=false,
        max_raster_mb=None,
        id_field=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn compile_selection<'py>(
        &self,
        py: Python<'py>,
        catalog_or_features: &Bound<'_, PyAny>,
        rules: &Bound<'_, PyAny>,
        zoom: Option<u8>,
        out_dir: PathBuf,
        features: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        compression: &str,
        jpeg_quality: u8,
        alpha: bool,
        clip_aoi: bool,
        target_crs: Option<String>,
        max_tiles: Option<usize>,
        overwrite: bool,
        max_raster_mb: Option<u64>,
        id_field: Option<&str>,
    ) -> PyResult<Bound<'py, PyList>> {
        self.compile_selection_impl(
            py,
            catalog_or_features,
            rules,
            zoom,
            out_dir,
            features,
            match_policy,
            fallback_levels,
            compression,
            jpeg_quality,
            alpha,
            clip_aoi,
            target_crs,
            max_tiles,
            overwrite,
            max_raster_mb,
            id_field,
        )
    }

    /// Reads a (possibly human-edited) `catalog.csv` and compiles every row with `select == 1`
    /// into a list of `BatchTaskSpec` dicts ready for `client.download_batch(...)`.
    #[pyo3(signature = (
        csv_path,
        features,
        zoom=None,
        out_dir=PathBuf::from("."),
        match_policy="on_or_before",
        fallback_levels=0,
        compression="jpeg_passthrough",
        jpeg_quality=85,
        alpha=false,
        clip_aoi=false,
        target_crs=None,
        max_tiles=None,
        overwrite=false,
        max_raster_mb=None,
        id_field=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn compile_from_catalog_csv<'py>(
        &self,
        py: Python<'py>,
        csv_path: PathBuf,
        features: &Bound<'_, PyAny>,
        zoom: Option<u8>,
        out_dir: PathBuf,
        match_policy: &str,
        fallback_levels: u8,
        compression: &str,
        jpeg_quality: u8,
        alpha: bool,
        clip_aoi: bool,
        target_crs: Option<String>,
        max_tiles: Option<usize>,
        overwrite: bool,
        max_raster_mb: Option<u64>,
        id_field: Option<&str>,
    ) -> PyResult<Bound<'py, PyList>> {
        self.compile_from_catalog_csv_impl(
            py,
            csv_path,
            features,
            zoom,
            out_dir,
            match_policy,
            fallback_levels,
            compression,
            jpeg_quality,
            alpha,
            clip_aoi,
            target_crs,
            max_tiles,
            overwrite,
            max_raster_mb,
            id_field,
        )
    }

    /// Dry-run download planner (zero imagery HTTP requests).
    #[pyo3(signature = (
        aoi,
        zoom,
        date=None,
        match_policy="on_or_before",
        fallback_levels=0,
        max_tiles=None,
        max_date_diff_days=None,
        force_no_limit=false,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn plan<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date: Option<&Bound<'_, PyAny>>,
        match_policy: &str,
        fallback_levels: u8,
        max_tiles: Option<usize>,
        max_date_diff_days: Option<u32>,
        force_no_limit: bool,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.plan_impl(
            py,
            aoi,
            zoom,
            date,
            match_policy,
            fallback_levels,
            max_tiles,
            max_date_diff_days,
            force_no_limit,
            source,
        )
    }

    /// Downloads historical imagery for `aoi` at `zoom` into an atomically finalized GeoTIFF,
    /// lossless GeoPackage (`.gpkg`), or MBTiles 1.3 (`.mbtiles`), with optional overviews/COG
    /// and Esri Wayback (`source="wayback"`) support.
    #[pyo3(signature = (
        aoi,
        zoom,
        date,
        out_path,
        match_policy="on_or_before",
        fallback_levels=0,
        compression="jpeg_passthrough",
        jpeg_quality=85,
        alpha=false,
        clip_aoi=false,
        target_crs=None,
        max_tiles=None,
        preview_png=None,
        provenance_json=None,
        world_file=false,
        overwrite=false,
        progress_cb=None,
        resample_mode="nearest",
        bigtiff="auto",
        max_date_diff_days=None,
        force_no_limit=false,
        source="google",
        pack="tif",
        overviews=false,
        cog=false,
        max_raster_mb=None,
        stac_json=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn download_geotiff<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date: &Bound<'_, PyAny>,
        out_path: PathBuf,
        match_policy: &str,
        fallback_levels: u8,
        compression: &str,
        jpeg_quality: u8,
        alpha: bool,
        clip_aoi: bool,
        target_crs: Option<String>,
        max_tiles: Option<usize>,
        preview_png: Option<PathBuf>,
        provenance_json: Option<&Bound<'_, PyAny>>,
        world_file: bool,
        overwrite: bool,
        progress_cb: Option<&Bound<'_, PyAny>>,
        resample_mode: &str,
        bigtiff: &str,
        max_date_diff_days: Option<u32>,
        force_no_limit: bool,
        source: &str,
        pack: &str,
        overviews: bool,
        cog: bool,
        max_raster_mb: Option<u64>,
        stac_json: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.download_geotiff_impl(
            py,
            aoi,
            zoom,
            date,
            out_path,
            match_policy,
            fallback_levels,
            compression,
            jpeg_quality,
            alpha,
            clip_aoi,
            target_crs,
            max_tiles,
            preview_png,
            provenance_json,
            world_file,
            overwrite,
            progress_cb,
            resample_mode,
            bigtiff,
            max_date_diff_days,
            force_no_limit,
            source,
            pack,
            overviews,
            cog,
            max_raster_mb,
            stac_json,
        )
    }

    /// Executes a batch of download tasks via the Global Flattened Batch Scheduler,
    /// with optional persistent `JobLedger` (`job_dir`), one-click `resume`, and `pack` / `overviews` / `cog`.
    #[pyo3(signature = (
        tasks,
        job_dir=None,
        resume=false,
        retry_only_retryable=false,
        pack="tif",
        overviews=false,
        cog=false,
        max_active_tasks=16,
        max_ram_mb=512,
        progress_cb=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn download_batch<'py>(
        &self,
        py: Python<'py>,
        tasks: &Bound<'_, PyAny>,
        job_dir: Option<PathBuf>,
        resume: bool,
        retry_only_retryable: bool,
        pack: &str,
        overviews: bool,
        cog: bool,
        max_active_tasks: usize,
        max_ram_mb: u64,
        progress_cb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.download_batch_impl(
            py,
            tasks,
            job_dir,
            resume,
            retry_only_retryable,
            pack,
            overviews,
            cog,
            max_active_tasks,
            max_ram_mb,
            progress_cb,
        )
    }

    /// Resolves every Keyhole tile intersecting `aoi` at `zoom` into a list of TilePlan dicts.
    #[pyo3(signature = (
        aoi,
        zoom,
        date=None,
        match_policy="on_or_before",
        fallback_levels=0,
        max_tiles=None,
        max_date_diff_days=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn resolve_tiles<'py>(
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
        self.resolve_tiles_impl(
            py,
            aoi,
            zoom,
            date,
            match_policy,
            fallback_levels,
            max_tiles,
            max_date_diff_days,
        )
    }

    /// Fetches (and optionally decodes into `(256, 256, 3)` uint8 NumPy arrays) a sequence of tile plans.
    #[pyo3(signature = (plans, decode=false))]
    fn fetch_tiles<'py>(
        &self,
        py: Python<'py>,
        plans: &Bound<'_, PyAny>,
        decode: bool,
    ) -> PyResult<Bound<'py, PyList>> {
        self.fetch_tiles_impl(py, plans, decode)
    }

    /// Fetches and composites historical imagery into an in-memory `(H, W, 3|4)` uint8 NumPy array + metadata dict.
    #[pyo3(signature = (
        aoi,
        zoom,
        date=None,
        match_policy="on_or_before",
        fallback_levels=0,
        alpha=false,
        clip_aoi=false,
        max_tiles=None,
        resample_mode="nearest",
        max_date_diff_days=None,
        force_no_limit=false,
        max_raster_mb=None,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn read_array<'py>(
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
        self.read_array_impl(
            py,
            aoi,
            zoom,
            date,
            match_policy,
            fallback_levels,
            alpha,
            clip_aoi,
            max_tiles,
            resample_mode,
            max_date_diff_days,
            force_no_limit,
            max_raster_mb,
            source,
        )
    }

    /// Renders a 256×256 or 512×512 Web Mercator (EPSG:3857) XYZ slippy tile as
    /// `(rgba_array, encoded_bytes, meta)` for Google Earth or Esri Wayback.
    #[pyo3(signature = (
        date,
        z,
        x,
        y,
        match_policy="on_or_before",
        fallback_levels=0,
        max_date_diff_days=None,
        lock_zoom=None,
        zoom_offset=0,
        default_fallback=None,
        default_layer_only=false,
        provider_include=None,
        provider_exclude=None,
        tile_size=256,
        output_format="png",
        jpeg_quality=88,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn render_xyz_tile<'py>(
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
        provider_include: Option<Vec<String>>,
        provider_exclude: Option<Vec<String>>,
        tile_size: u32,
        output_format: &str,
        jpeg_quality: u8,
        source: &str,
    ) -> PyResult<PyRenderedXyzTile<'py>> {
        self.render_xyz_tile_impl(
            py,
            date,
            z,
            x,
            y,
            match_policy,
            fallback_levels,
            max_date_diff_days,
            lock_zoom,
            zoom_offset,
            default_fallback,
            default_layer_only,
            provider_include.unwrap_or_default(),
            provider_exclude.unwrap_or_default(),
            tile_size,
            output_format,
            jpeg_quality,
            source,
        )
    }

    /// Probes the exact resolved tile metadata (acquisition date, epoch, copyright, fallback depth)
    /// at geographic point `(lon, lat)` and zoom `zoom` without downloading imagery bytes.
    #[pyo3(signature = (
        lon,
        lat,
        zoom,
        date=None,
        match_policy="on_or_before",
        fallback_levels=6,
        max_date_diff_days=None,
        lock_zoom=None,
        zoom_offset=0,
        default_fallback=None,
        default_layer_only=false,
        provider_include=None,
        provider_exclude=None,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn identify_point<'py>(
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
        provider_include: Option<Vec<String>>,
        provider_exclude: Option<Vec<String>>,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.identify_point_impl(
            py,
            lon,
            lat,
            zoom,
            date,
            match_policy,
            fallback_levels,
            max_date_diff_days,
            lock_zoom,
            zoom_offset,
            default_fallback,
            default_layer_only,
            provider_include.unwrap_or_default(),
            provider_exclude.unwrap_or_default(),
            source,
        )
    }

    /// Inspects per-tile resolution quality (exact date, fallback zoom, default-layer, missing)
    /// across an AOI viewport and returns a GeoJSON FeatureCollection QA report.
    #[pyo3(signature = (
        aoi,
        zoom,
        date=None,
        match_policy="on_or_before",
        fallback_levels=6,
        max_date_diff_days=None,
        lock_zoom=None,
        zoom_offset=0,
        default_fallback=None,
        default_layer_only=false,
        provider_include=None,
        provider_exclude=None,
        max_tiles=None,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn inspect_viewport<'py>(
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
        provider_include: Option<Vec<String>>,
        provider_exclude: Option<Vec<String>>,
        max_tiles: Option<usize>,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.inspect_viewport_impl(
            py,
            aoi,
            zoom,
            date,
            match_policy,
            fallback_levels,
            max_date_diff_days,
            lock_zoom,
            zoom_offset,
            default_fallback,
            default_layer_only,
            provider_include.unwrap_or_default(),
            provider_exclude.unwrap_or_default(),
            max_tiles,
            source,
        )
    }

    /// Renders a centered `size × size` Web Mercator patch around `(lon, lat)` at zoom `zoom`
    /// (for multi-date filmstrip comparison) as `(encoded_bytes, meta)`.
    #[pyo3(signature = (
        lon,
        lat,
        zoom,
        size=256,
        date=None,
        match_policy="on_or_before",
        fallback_levels=4,
        max_date_diff_days=None,
        lock_zoom=None,
        zoom_offset=0,
        default_fallback=None,
        default_layer_only=false,
        provider_include=None,
        provider_exclude=None,
        output_format="auto",
        jpeg_quality=88,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn render_point_patch<'py>(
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
        provider_include: Option<Vec<String>>,
        provider_exclude: Option<Vec<String>>,
        output_format: &str,
        jpeg_quality: u8,
        source: &str,
    ) -> PyResult<(Bound<'py, PyBytes>, Bound<'py, PyDict>)> {
        self.render_point_patch_impl(
            py,
            lon,
            lat,
            zoom,
            size,
            date,
            match_policy,
            fallback_levels,
            max_date_diff_days,
            lock_zoom,
            zoom_offset,
            default_fallback,
            default_layer_only,
            provider_include.unwrap_or_default(),
            provider_exclude.unwrap_or_default(),
            output_format,
            jpeg_quality,
            source,
        )
    }

    /// Dumps validated raw tile JPEGs into `out_dir/{z}/{col}/{row}.jpg` (or custom `format_template`)
    /// with optional `manifest.json`.
    #[pyo3(signature = (
        aoi,
        zoom,
        date,
        out_dir,
        match_policy="on_or_before",
        fallback_levels=0,
        max_tiles=None,
        write_manifest=true,
        force_no_limit=false,
        max_date_diff_days=None,
        format_template=None,
        progress_cb=None,
        source="google",
    ))]
    #[allow(clippy::too_many_arguments)]
    fn dump_tiles<'py>(
        &self,
        py: Python<'py>,
        aoi: &Bound<'_, PyAny>,
        zoom: u8,
        date: &Bound<'_, PyAny>,
        out_dir: PathBuf,
        match_policy: &str,
        fallback_levels: u8,
        max_tiles: Option<usize>,
        write_manifest: bool,
        force_no_limit: bool,
        max_date_diff_days: Option<u32>,
        format_template: Option<String>,
        progress_cb: Option<&Bound<'_, PyAny>>,
        source: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.dump_tiles_impl(
            py,
            aoi,
            zoom,
            date,
            out_dir,
            match_policy,
            fallback_levels,
            max_tiles,
            write_manifest,
            force_no_limit,
            max_date_diff_days,
            format_template,
            progress_cb,
            source,
        )
    }

    /// Loads or refreshes `dbRoot.v5` and returns its metadata dict.
    #[pyo3(signature = (force_refresh=false))]
    fn dbroot_info<'py>(
        &self,
        py: Python<'py>,
        force_refresh: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.dbroot_info_impl(py, force_refresh)
    }

    /// Looks up a cached provider copyright string by `provider_id` (requires `dbRoot` to be loaded).
    fn provider_copyright(&self, py: Python<'_>, provider_id: u32) -> PyResult<Option<String>> {
        self.provider_copyright_impl(py, provider_id)
    }

    /// Fetches, decrypts, decompresses, and parses a single `qp-*` quadtree packet.
    fn get_packet<'py>(
        &self,
        py: Python<'py>,
        prefix: &str,
        epoch: u32,
    ) -> PyResult<Bound<'py, PyDict>> {
        self.get_packet_impl(py, prefix, epoch)
    }

    /// Fetches, decrypts, and validates a single raw Keyhole JPEG tile as `bytes`.
    #[pyo3(signature = (path, epoch, date=None, is_default_layer=false))]
    fn fetch_raw_tile<'py>(
        &self,
        py: Python<'py>,
        path: &str,
        epoch: u32,
        date: Option<&Bound<'_, PyAny>>,
        is_default_layer: bool,
    ) -> PyResult<Bound<'py, PyBytes>> {
        self.fetch_raw_tile_impl(py, path, epoch, date, is_default_layer)
    }

    /// Returns a snapshot of cumulative engine, BFS, tile, and egress metrics.
    fn metrics<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.metrics_impl(py)
    }

    /// Returns L1/L2/L3 cache statistics.
    fn cache_stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.cache_stats_impl(py)
    }

    /// Prunes persistent cache entries down to at most `max_bytes`.
    fn cache_prune<'py>(&self, py: Python<'py>, max_bytes: u64) -> PyResult<Bound<'py, PyAny>> {
        self.cache_prune_impl(py, max_bytes)
    }

    /// Clears cache tiers (`"all"`, `"dbroot"`, `"packets"`, `"tiles"`, or `"negative"`).
    #[pyo3(signature = (scope="all"))]
    fn cache_clear(&self, py: Python<'_>, scope: &str) -> PyResult<()> {
        self.cache_clear_impl(py, scope)
    }

    /// Flushes any pending buffered SQLite WAL writes cleanly to disk.
    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        self.flush_impl(py)
    }
}
