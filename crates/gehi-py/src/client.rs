use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use gehi_core::export::{
    CogOptions, GpkgRasterWriter, GpkgTileCrs, MbtilesOptions, MbtilesWriter,
    build_cog_or_overviews, keyhole_row_to_gpkg_row,
};
use gehi_core::provider::{
    ImagerySource as ProviderSource, WaybackClient, WaybackRelease, aoi_to_xyz_tiles,
};
use gehi_core::{
    AvailabilityOptions, BatchDownloadTask, BatchGpkgGroup, BatchGpkgLayerSpec, BatchOptions,
    CacheConfig, CacheManager, CatalogEntry, CatalogFeatureSummary, CatalogOptions, CatalogReport,
    DateMatchPolicy, DownloadOptions, DumpOptions, DumpReport, EgressConfig, EgressPool,
    EgressPoolConfig, EngineConfig, GehiEngine, GehiError as CoreGehiError,
    ImagerySource as CatalogSource, PackedDate, ResolveOptions,
    compile_from_catalog_csv as core_compile_from_catalog_csv,
    compile_selection as core_compile_selection,
};
use numpy::PyArray3;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use tokio::runtime::Runtime;

use crate::errors::to_py_err;
use crate::types::{
    PackFormat, PyRenderedXyzTile, batch_task_to_py, bbox_to_py, build_progress_callback,
    fetched_tile_to_py, parse_aoi, parse_bigtiff, parse_cache_mode, parse_clear_scope,
    parse_compression, parse_date, parse_feature_specs, parse_match_policy, parse_optional_date,
    parse_pack_format, parse_provenance_arg, parse_resample_mode, parse_selection_rules,
    parse_source, py_to_json_value, py_to_tile_plan, quadtree_packet_to_py, raster_buffer_to_py,
    rendered_xyz_to_py, tile_plan_to_py, to_py_via_serde, validate_template_safety,
};

#[pyclass(name = "Client")]
pub struct PyClient {
    runtime: Arc<Runtime>,
    engine: RwLock<Option<Arc<GehiEngine>>>,
    wayback: RwLock<Option<Arc<WaybackClient>>>,
    wayback_config_url: Option<String>,
    wayback_tilemap_base_url: Option<String>,
}

impl PyClient {
    fn get_engine(&self, py: Python<'_>) -> PyResult<Arc<GehiEngine>> {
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

    fn get_wayback(&self, py: Python<'_>) -> PyResult<Arc<WaybackClient>> {
        {
            let guard = self
                .wayback
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(wb) = guard.as_ref() {
                return Ok(Arc::clone(wb));
            }
        }

        let engine = self.get_engine(py)?;
        let cfg = engine.config().clone();
        let wb_cfg_url = self.wayback_config_url.clone();
        let wb_tilemap_url = self.wayback_tilemap_base_url.clone();
        let rt = Arc::clone(&self.runtime);

        let wb_res = py.detach(move || -> gehi_core::Result<Arc<WaybackClient>> {
            let _guard = rt.enter();
            let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
            let disable_sys_proxy =
                cfg.disable_system_proxy || cfg.base_url_override.is_some() || wb_cfg_url.is_some();
            let egress = Arc::new(EgressPool::with_options(
                cfg.egresses,
                timeout,
                cfg.max_retries,
                cfg.allow_custom_hosts,
                disable_sys_proxy,
                cfg.aimd_overrides,
            )?);
            let cache = Arc::new(CacheManager::new(cfg.cache)?);
            let client = match (wb_cfg_url, wb_tilemap_url) {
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
            Ok(Arc::new(client))
        });

        let wb = wb_res.map_err(|e| to_py_err(py, e))?;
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
    fn block_on_cancellable<F, T>(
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

    fn block_on<F, T>(&self, py: Python<'_>, fut: F) -> PyResult<T>
    where
        F: std::future::Future<Output = gehi_core::Result<T>> + Send,
        T: Send,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let callback_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
        self.block_on_cancellable(py, cancel, callback_err, fut)
    }
}

fn select_wayback_release(
    releases: &[WaybackRelease],
    target_date: Option<PackedDate>,
    policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
) -> gehi_core::Result<&WaybackRelease> {
    if releases.is_empty() {
        return Err(CoreGehiError::no_data("No Esri Wayback releases available"));
    }
    let Some(target) = target_date else {
        return Ok(&releases[0]);
    };

    let target_days = packed_date_to_days(target);
    let diff_ok = |d: PackedDate| -> bool {
        match max_date_diff_days {
            Some(max_d) => {
                (packed_date_to_days(d) - target_days).unsigned_abs() <= u64::from(max_d)
            }
            None => true,
        }
    };

    let picked = match policy {
        DateMatchPolicy::Exact => releases.iter().find(|r| r.release_date == target),
        DateMatchPolicy::OnOrBefore => releases
            .iter()
            .filter(|r| r.release_date <= target && diff_ok(r.release_date))
            .max_by_key(|r| (r.release_date, r.release_num)),
        DateMatchPolicy::OnOrAfter => releases
            .iter()
            .filter(|r| r.release_date >= target && diff_ok(r.release_date))
            .min_by_key(|r| (r.release_date, std::cmp::Reverse(r.release_num))),
        DateMatchPolicy::Closest => releases
            .iter()
            .filter(|r| diff_ok(r.release_date))
            .min_by_key(|r| {
                let delta = packed_date_to_days(r.release_date) - target_days;
                (
                    delta.unsigned_abs(),
                    delta > 0,
                    std::cmp::Reverse(r.release_num),
                )
            }),
    };

    picked.ok_or_else(|| {
        CoreGehiError::no_data(format!(
            "No Esri Wayback release matched target date {} with policy {:?}",
            target.to_iso(),
            policy
        ))
    })
}

fn packed_date_to_days(d: PackedDate) -> i64 {
    let y = i64::from(d.year());
    let m = i64::from(d.month());
    let day = i64::from(d.day());
    // Civil date to days since epoch (Howard Hinnant algorithm).
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn sanitize_layer_name(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s.as_bytes()[0].is_ascii_digit() {
        s.insert_str(0, "imagery_");
    }
    s
}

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
            disable_system_proxy,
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

    // =========================================================================
    // Tier 1: High-Level API
    // =========================================================================

    /// Checks upstream connectivity (`dbRoot.v5`), cache health, egress pool, and `gdalwarp`.
    fn doctor<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let report = self.block_on(py, async move { engine.doctor().await })?;
        to_py_via_serde(py, &report)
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
        let max_z = max_zoom.unwrap_or(min_zoom);
        let src = parse_source(py, source)?;

        match src {
            ProviderSource::Google => {
                let engine = self.get_engine(py)?;
                let res = self.block_on(py, async move {
                    engine
                        .query_point(lon, lat, min_zoom, max_z, fallback_levels)
                        .await
                })?;
                to_py_via_serde(py, &res)
            }
            ProviderSource::Wayback => {
                if min_zoom > max_z {
                    return Err(to_py_err(
                        py,
                        CoreGehiError::invalid_input(format!(
                            "min_zoom ({min_zoom}) cannot exceed max_zoom ({max_z})"
                        )),
                    ));
                }
                let wb = self.get_wayback(py)?;
                let per_zoom_releases = self.block_on(py, async move {
                    let mut out = Vec::new();
                    for z in min_zoom..=max_z {
                        let rels = wb.query_local_changes(lon, lat, z).await?;
                        out.push((z, rels));
                    }
                    Ok(out)
                })?;
                let mut all_dates: BTreeSet<String> = BTreeSet::new();
                let py_per_zoom = PyList::empty(py);
                for (z, rels) in per_zoom_releases {
                    let dates: Vec<String> = rels.iter().map(|r| r.release_date.to_iso()).collect();
                    for d in &dates {
                        all_dates.insert(d.clone());
                    }
                    let z_dict = PyDict::new(py);
                    z_dict.set_item("zoom", z)?;
                    z_dict.set_item("dates", dates)?;
                    z_dict.set_item("releases", to_py_via_serde(py, &rels)?)?;
                    py_per_zoom.append(z_dict)?;
                }
                let res = PyDict::new(py);
                res.set_item("source", "wayback")?;
                res.set_item("lon", lon)?;
                res.set_item("lat", lat)?;
                res.set_item("min_zoom", min_zoom)?;
                res.set_item("max_zoom", max_z)?;
                res.set_item("all_dates", all_dates.into_iter().collect::<Vec<_>>())?;
                res.set_item("per_zoom", py_per_zoom)?;
                Ok(res.into_any())
            }
            ProviderSource::All => {
                let engine = self.get_engine(py)?;
                let wb = self.get_wayback(py)?;
                let (ge_res, wb_per_zoom) = self.block_on(py, async move {
                    let ge = engine
                        .query_point(lon, lat, min_zoom, max_z, fallback_levels)
                        .await?;
                    let mut wb_out = Vec::new();
                    for z in min_zoom..=max_z {
                        let rels = wb.query_local_changes(lon, lat, z).await?;
                        wb_out.push((z, rels));
                    }
                    Ok((ge, wb_out))
                })?;

                let mut all_dates: BTreeSet<String> = ge_res.all_dates.iter().cloned().collect();
                let wb_list = PyList::empty(py);
                let mut wb_dates: BTreeSet<String> = BTreeSet::new();
                for (z, rels) in wb_per_zoom {
                    let dates: Vec<String> = rels.iter().map(|r| r.release_date.to_iso()).collect();
                    for d in &dates {
                        all_dates.insert(d.clone());
                        wb_dates.insert(d.clone());
                    }
                    let zd = PyDict::new(py);
                    zd.set_item("zoom", z)?;
                    zd.set_item("dates", dates)?;
                    zd.set_item("releases", to_py_via_serde(py, &rels)?)?;
                    wb_list.append(zd)?;
                }
                let wb_dict = PyDict::new(py);
                wb_dict.set_item("source", "wayback")?;
                wb_dict.set_item("all_dates", wb_dates.into_iter().collect::<Vec<_>>())?;
                wb_dict.set_item("per_zoom", wb_list)?;

                let res = PyDict::new(py);
                res.set_item("source", "all")?;
                res.set_item("lon", lon)?;
                res.set_item("lat", lat)?;
                res.set_item("min_zoom", min_zoom)?;
                res.set_item("max_zoom", max_z)?;
                res.set_item("all_dates", all_dates.into_iter().collect::<Vec<_>>())?;
                res.set_item("google", to_py_via_serde(py, &ge_res)?)?;
                res.set_item("wayback", wb_dict)?;
                Ok(res.into_any())
            }
        }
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
        if !min_coverage.is_finite() || !(0.0..=1.0).contains(&min_coverage) {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("min_coverage must be a finite float in [0.0, 1.0]"),
            ));
        }
        let parsed_aoi = parse_aoi(py, aoi)?;
        let start_date = parse_optional_date(py, date_from)?;
        let end_date = parse_optional_date(py, date_to)?;
        let src = parse_source(py, source)?;

        match src {
            ProviderSource::Google => {
                let opts = AvailabilityOptions {
                    fallback_levels,
                    include_geojson,
                    start_date,
                    end_date,
                };
                let engine = self.get_engine(py)?;
                let mut res = self.block_on(py, async move {
                    engine.query_availability(&parsed_aoi, zoom, &opts).await
                })?;
                if min_coverage > 0.0 {
                    res.dates.retain(|d| d.coverage_ratio >= min_coverage);
                }
                to_py_via_serde(py, &res)
            }
            ProviderSource::Wayback => {
                let wb = self.get_wayback(py)?;
                let aoi_clone = parsed_aoi.clone();
                let mut covs = self.block_on(py, async move {
                    wb.query_aoi_availability(&aoi_clone, zoom, start_date, end_date)
                        .await
                })?;
                if min_coverage > 0.0 {
                    covs.retain(|c| c.coverage_ratio >= min_coverage);
                }
                let py_dates = PyList::empty(py);
                for c in &covs {
                    let d = PyDict::new(py);
                    d.set_item("date", c.release_date.to_iso())?;
                    d.set_item("packed_date", c.release_date.0)?;
                    d.set_item("release_num", c.release_num)?;
                    d.set_item("item_title", &c.item_title)?;
                    d.set_item("sampled_tiles", c.sampled_tiles)?;
                    d.set_item("changed_tiles", c.changed_tiles)?;
                    d.set_item("coverage_ratio", c.coverage_ratio)?;
                    py_dates.append(d)?;
                }
                let out = PyDict::new(py);
                out.set_item("source", "wayback")?;
                out.set_item("zoom", zoom)?;
                out.set_item("bounds", bbox_to_py(py, parsed_aoi.bounds())?)?;
                out.set_item("dates", py_dates)?;
                Ok(out.into_any())
            }
            ProviderSource::All => {
                let opts = AvailabilityOptions {
                    fallback_levels,
                    include_geojson,
                    start_date,
                    end_date,
                };
                let engine = self.get_engine(py)?;
                let wb = self.get_wayback(py)?;
                let aoi_ge = parsed_aoi.clone();
                let aoi_wb = parsed_aoi.clone();
                let (mut ge_res, mut wb_covs) = self.block_on(py, async move {
                    let ge = engine.query_availability(&aoi_ge, zoom, &opts).await?;
                    let wb_c = wb
                        .query_aoi_availability(&aoi_wb, zoom, start_date, end_date)
                        .await?;
                    Ok((ge, wb_c))
                })?;
                if min_coverage > 0.0 {
                    ge_res.dates.retain(|d| d.coverage_ratio >= min_coverage);
                    wb_covs.retain(|c| c.coverage_ratio >= min_coverage);
                }
                let wb_dates = PyList::empty(py);
                for c in &wb_covs {
                    let d = PyDict::new(py);
                    d.set_item("date", c.release_date.to_iso())?;
                    d.set_item("packed_date", c.release_date.0)?;
                    d.set_item("release_num", c.release_num)?;
                    d.set_item("item_title", &c.item_title)?;
                    d.set_item("sampled_tiles", c.sampled_tiles)?;
                    d.set_item("changed_tiles", c.changed_tiles)?;
                    d.set_item("coverage_ratio", c.coverage_ratio)?;
                    wb_dates.append(d)?;
                }
                let wb_dict = PyDict::new(py);
                wb_dict.set_item("source", "wayback")?;
                wb_dict.set_item("zoom", zoom)?;
                wb_dict.set_item("bounds", bbox_to_py(py, parsed_aoi.bounds())?)?;
                wb_dict.set_item("dates", wb_dates)?;

                let out = PyDict::new(py);
                out.set_item("source", "all")?;
                out.set_item("zoom", zoom)?;
                out.set_item("bounds", bbox_to_py(py, parsed_aoi.bounds())?)?;
                out.set_item("google", to_py_via_serde(py, &ge_res)?)?;
                out.set_item("wayback", wb_dict)?;
                Ok(out.into_any())
            }
        }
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
        if !min_coverage.is_finite() || !(0.0..=1.0).contains(&min_coverage) {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("min_coverage must be a finite float in [0.0, 1.0]"),
            ));
        }
        let specs = parse_feature_specs(py, features, id_field)?;
        let start_date = parse_optional_date(py, date_from)?;
        let end_date = parse_optional_date(py, date_to)?;
        let src = parse_source(py, source)?;

        let report = match src {
            ProviderSource::Google => {
                let opts = CatalogOptions {
                    zoom,
                    date_from: start_date,
                    date_to: end_date,
                    min_coverage,
                    provider_include,
                    provider_exclude,
                    source: CatalogSource::GoogleEarth,
                    fallback_levels,
                    max_tiles,
                    force_no_limit,
                };
                let engine = self.get_engine(py)?;
                self.block_on(py, async move { engine.query_catalog(&specs, &opts).await })?
            }
            ProviderSource::Wayback => {
                let wb = self.get_wayback(py)?;
                self.block_on(py, async move {
                    let mut summaries = Vec::with_capacity(specs.len());
                    let mut entries = Vec::new();
                    let mut total_unique = 0usize;
                    for feat in &specs {
                        let xyz = aoi_to_xyz_tiles(&feat.aoi, zoom)?;
                        total_unique += xyz.len();
                        let covs = wb
                            .query_aoi_availability(&feat.aoi, zoom, start_date, end_date)
                            .await?;
                        let mut dates_avail = 0usize;
                        let mut best_cov = 0.0f64;
                        for c in covs {
                            if c.coverage_ratio < min_coverage {
                                continue;
                            }
                            dates_avail += 1;
                            if c.coverage_ratio > best_cov {
                                best_cov = c.coverage_ratio;
                            }
                            entries.push(CatalogEntry {
                                feature_id: feat.id.clone(),
                                source: CatalogSource::EsriWayback,
                                date: c.release_date.to_iso(),
                                packed_date: c.release_date,
                                year: c.release_date.year() as u16,
                                month: c.release_date.month() as u8,
                                provider_id: c.release_num,
                                provider_name: c.item_title,
                                coverage_ratio: c.coverage_ratio,
                                exact_tiles: c.changed_tiles,
                                total_tiles: c.sampled_tiles,
                                zoom,
                                select: false,
                            });
                        }
                        summaries.push(CatalogFeatureSummary {
                            feature_id: feat.id.clone(),
                            total_tiles: xyz.len(),
                            dates_available: dates_avail,
                            best_coverage_ratio: best_cov,
                        });
                    }
                    Ok(CatalogReport {
                        source: CatalogSource::EsriWayback,
                        zoom,
                        feature_count: specs.len(),
                        total_tiles_unique: total_unique,
                        qp_requests_http: 0,
                        qp_cache_hits: 0,
                        features: summaries,
                        entries,
                    })
                })?
            }
            ProviderSource::All => {
                let opts = CatalogOptions {
                    zoom,
                    date_from: start_date,
                    date_to: end_date,
                    min_coverage,
                    provider_include,
                    provider_exclude,
                    source: CatalogSource::GoogleEarth,
                    fallback_levels,
                    max_tiles,
                    force_no_limit,
                };
                let engine = self.get_engine(py)?;
                let wb = self.get_wayback(py)?;
                self.block_on(py, async move {
                    let mut ge_rep = engine.query_catalog(&specs, &opts).await?;
                    for feat in &specs {
                        let covs = wb
                            .query_aoi_availability(&feat.aoi, zoom, start_date, end_date)
                            .await?;
                        for c in covs {
                            if c.coverage_ratio < min_coverage {
                                continue;
                            }
                            ge_rep.entries.push(CatalogEntry {
                                feature_id: feat.id.clone(),
                                source: CatalogSource::EsriWayback,
                                date: c.release_date.to_iso(),
                                packed_date: c.release_date,
                                year: c.release_date.year() as u16,
                                month: c.release_date.month() as u8,
                                provider_id: c.release_num,
                                provider_name: c.item_title,
                                coverage_ratio: c.coverage_ratio,
                                exact_tiles: c.changed_tiles,
                                total_tiles: c.sampled_tiles,
                                zoom,
                                select: false,
                            });
                        }
                    }
                    Ok(ge_rep)
                })?
            }
        };

        if let Some(csv_p) = &out_csv {
            report
                .write_catalog_csv(csv_p)
                .map_err(|e| to_py_err(py, e))?;
        }
        if let Some(mat_p) = &out_matrix {
            report
                .write_coverage_matrix_csv(mat_p)
                .map_err(|e| to_py_err(py, e))?;
        }

        let py_rep = to_py_via_serde(py, &report)?;
        if let Ok(d) = py_rep.cast::<PyDict>() {
            if let Some(csv_p) = out_csv {
                d.set_item("csv_path", csv_p.to_string_lossy().as_ref())?;
            }
            if let Some(mat_p) = out_matrix {
                d.set_item("matrix_path", mat_p.to_string_lossy().as_ref())?;
            }
        }
        Ok(py_rep)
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
        let parsed_rules = parse_selection_rules(py, rules)?;
        let policy = parse_match_policy(py, match_policy)?;
        let (comp, jpeg_passthrough) = parse_compression(py, compression, jpeg_quality)?;

        let base_opts = DownloadOptions {
            match_policy: policy,
            fallback_levels,
            compression: comp,
            jpeg_passthrough,
            alpha,
            clip_to_aoi: clip_aoi,
            target_crs,
            max_tiles,
            overwrite,
            max_raster_bytes: max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
            ..DownloadOptions::default()
        };

        let is_catalog_dict = catalog_or_features
            .cast::<PyDict>()
            .ok()
            .map(|d| {
                let has_entries = d.contains("entries").unwrap_or(false);
                let has_features = d.contains("features").unwrap_or(false);
                has_entries && has_features
            })
            .unwrap_or(false);

        let (catalog, specs) = if is_catalog_dict {
            let val = py_to_json_value(py, catalog_or_features)?;
            let mut cat: CatalogReport = serde_json::from_value(val).map_err(|e| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(format!("Invalid CatalogReport dict: {e}")),
                )
            })?;
            if let Some(z) = zoom {
                cat.zoom = z;
            }
            let feats_obj = features.ok_or_else(|| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(
                        "compile_selection requires features=... when first argument is a CatalogReport dict",
                    ),
                )
            })?;
            let specs = parse_feature_specs(py, feats_obj, id_field)?;
            (cat, specs)
        } else {
            let z = zoom.ok_or_else(|| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(
                        "compile_selection requires zoom when first argument is features",
                    ),
                )
            })?;
            let specs = parse_feature_specs(py, catalog_or_features, id_field)?;
            let opts = CatalogOptions {
                zoom: z,
                fallback_levels,
                max_tiles,
                ..CatalogOptions::default()
            };
            let engine = self.get_engine(py)?;
            let specs_clone = specs.clone();
            let cat = self.block_on(py, async move {
                engine.query_catalog(&specs_clone, &opts).await
            })?;
            (cat, specs)
        };

        let tasks = core_compile_selection(&catalog, &specs, &parsed_rules, &out_dir, &base_opts)
            .map_err(|e| to_py_err(py, e))?;

        let list = PyList::empty(py);
        for t in &tasks {
            list.append(batch_task_to_py(py, t)?)?;
        }
        Ok(list)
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
        let specs = parse_feature_specs(py, features, id_field)?;
        let policy = parse_match_policy(py, match_policy)?;
        let (comp, jpeg_passthrough) = parse_compression(py, compression, jpeg_quality)?;

        let base_opts = DownloadOptions {
            match_policy: policy,
            fallback_levels,
            compression: comp,
            jpeg_passthrough,
            alpha,
            clip_to_aoi: clip_aoi,
            target_crs,
            max_tiles,
            overwrite,
            max_raster_bytes: max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
            ..DownloadOptions::default()
        };

        let mut tasks = core_compile_from_catalog_csv(&csv_path, &specs, &out_dir, &base_opts)
            .map_err(|e| to_py_err(py, e))?;

        if let Some(z_override) = zoom {
            for t in &mut tasks {
                t.zoom = z_override;
            }
        }

        let list = PyList::empty(py);
        for t in &tasks {
            list.append(batch_task_to_py(py, t)?)?;
        }
        Ok(list)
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
    ) -> PyResult<Bound<'py, PyAny>> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;

        let opts = DownloadOptions {
            target_date,
            match_policy: policy,
            max_date_diff_days,
            fallback_levels,
            max_tiles,
            force_no_limit,
            ..DownloadOptions::default()
        };

        let engine = self.get_engine(py)?;
        let plan = self.block_on(py, async move {
            engine.plan_download(&parsed_aoi, zoom, &opts).await
        })?;
        to_py_via_serde(py, &plan)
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
    ) -> PyResult<Bound<'py, PyAny>> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, Some(date))?;
        let policy = parse_match_policy(py, match_policy)?;
        let (comp, jpeg_passthrough) = parse_compression(py, compression, jpeg_quality)?;
        let resample = parse_resample_mode(py, resample_mode)?;
        let bigtiff_mode = parse_bigtiff(py, bigtiff)?;
        let (write_provenance, provenance_path) = parse_provenance_arg(py, provenance_json)?;
        let src = parse_source(py, source)?;
        let pack_fmt = parse_pack_format(py, pack)?;

        if src == ProviderSource::All {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "download_geotiff requires source='google' or source='wayback' (not 'all')",
                ),
            ));
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let callback_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
        let progress = build_progress_callback(
            py,
            progress_cb,
            Arc::clone(&cancel),
            Arc::clone(&callback_err),
        )?;

        match (src, pack_fmt) {
            (ProviderSource::Google, PackFormat::Tif) => {
                let opts = DownloadOptions {
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                    fallback_levels,
                    resample_mode: resample,
                    compression: comp,
                    jpeg_passthrough: jpeg_passthrough && !overviews && !cog,
                    alpha,
                    clip_to_aoi: clip_aoi,
                    bigtiff: bigtiff_mode,
                    world_file,
                    preview_png,
                    write_provenance,
                    provenance_path,
                    target_crs,
                    max_tiles,
                    force_no_limit,
                    overwrite,
                    max_raster_bytes: max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
                    ..DownloadOptions::default()
                };
                let engine = self.get_engine(py)?;
                let out_path_clone = out_path.clone();
                let cancel_for_fut = Arc::clone(&cancel);
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    engine
                        .download_geotiff(
                            &parsed_aoi,
                            zoom,
                            &out_path_clone,
                            &opts,
                            Some(cancel_for_fut),
                            progress,
                        )
                        .await
                })?;

                let cog_report = if overviews || cog {
                    let cog_opts = CogOptions {
                        compression: comp,
                        bigtiff: bigtiff_mode,
                        overwrite: true,
                        force_pure_rust: overviews && !cog,
                        ..CogOptions::default()
                    };
                    let p = out_path.clone();
                    Some(
                        py.detach(move || build_cog_or_overviews(&p, &p, &cog_opts))
                            .map_err(|e| to_py_err(py, e))?,
                    )
                } else {
                    None
                };

                let py_rep = to_py_via_serde(py, &report)?;
                if let Some(cr) = cog_report
                    && let Ok(d) = py_rep.cast::<PyDict>()
                {
                    d.set_item("cog", to_py_via_serde(py, &cr)?)?;
                }
                Ok(py_rep)
            }
            (ProviderSource::Google, PackFormat::Gpkg) => {
                let engine = self.get_engine(py)?;
                let resolve_opts = ResolveOptions {
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                    fallback_levels,
                    max_tiles,
                };
                let out_clone = out_path.clone();
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let plans = engine
                        .resolve_tiles(&parsed_aoi, zoom, &resolve_opts)
                        .await?;
                    let fetched = engine.fetch_tiles(&plans, false).await?;
                    let mut raw_tiles: Vec<(u32, u32, Vec<u8>)> = Vec::new();
                    for item in fetched {
                        if let Some(jpeg) = item.jpeg_bytes {
                            let gpkg_row =
                                keyhole_row_to_gpkg_row(zoom, item.plan.target_tile.row)?;
                            raw_tiles.push((item.plan.target_tile.col, gpkg_row, jpeg));
                        }
                    }
                    if raw_tiles.is_empty() {
                        return Err(CoreGehiError::no_data(
                            "No imagery tiles available to pack into GeoPackage",
                        ));
                    }
                    let layer_name = sanitize_layer_name(
                        &target_date
                            .map(|d| format!("ge_{}", d.to_iso()))
                            .unwrap_or_else(|| format!("ge_z{zoom}")),
                    );
                    let tile_refs: Vec<(u32, u32, &[u8])> = raw_tiles
                        .iter()
                        .map(|(c, r, b)| (*c, *r, b.as_slice()))
                        .collect();
                    let mut writer = GpkgRasterWriter::create(&out_clone, overwrite)?;
                    writer.add_layer(
                        &layer_name,
                        GpkgTileCrs::Epsg4326Keyhole,
                        zoom,
                        &tile_refs,
                    )?;
                    writer.finish()
                })?;
                to_py_via_serde(py, &report)
            }
            (ProviderSource::Google, PackFormat::Mbtiles) => {
                let engine = self.get_engine(py)?;
                let out_clone = out_path.clone();
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let eff_date = match target_date {
                        Some(d) => d,
                        None => {
                            let avail = engine
                                .query_availability(
                                    &parsed_aoi,
                                    zoom,
                                    &AvailabilityOptions::default(),
                                )
                                .await?;
                            avail.dates.last().map(|d| d.packed_date).ok_or_else(|| {
                                CoreGehiError::no_data(
                                    "No dated imagery found to pack into MBTiles",
                                )
                            })?
                        }
                    };
                    let xyz_tiles = aoi_to_xyz_tiles(&parsed_aoi, zoom)?;
                    if xyz_tiles.is_empty() {
                        return Err(CoreGehiError::no_data(
                            "AOI produced zero XYZ tiles for MBTiles",
                        ));
                    }
                    let mut rendered: Vec<(u32, u32, Vec<u8>)> =
                        Vec::with_capacity(xyz_tiles.len());
                    for t in xyz_tiles {
                        let r = engine
                            .render_xyz_tile(eff_date, t.z, t.x, t.y, policy)
                            .await?;
                        rendered.push((t.x, t.y, r.png_bytes));
                    }
                    let refs: Vec<(u32, u32, &[u8])> = rendered
                        .iter()
                        .map(|(x, y, b)| (*x, *y, b.as_slice()))
                        .collect();
                    let mut writer = MbtilesWriter::create(
                        &out_clone,
                        MbtilesOptions {
                            name: format!("gehi_{}", eff_date.to_iso()),
                            format: Some("png".to_owned()),
                            description: Some("Google Earth Historical Imagery".to_owned()),
                            overwrite,
                        },
                    )?;
                    writer.add_tiles(zoom, &refs)?;
                    writer.finish()
                })?;
                to_py_via_serde(py, &report)
            }
            (ProviderSource::Wayback, PackFormat::Tif) => {
                let wb = self.get_wayback(py)?;
                let out_clone = out_path.clone();
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let releases = wb.fetch_releases(false).await?;
                    let rel =
                        select_wayback_release(&releases, target_date, policy, max_date_diff_days)?
                            .clone();
                    wb.download_geotiff(
                        &parsed_aoi,
                        zoom,
                        &rel,
                        &out_clone,
                        comp,
                        alpha,
                        clip_aoi,
                        overwrite,
                    )
                    .await
                })?;

                let cog_report = if overviews || cog {
                    let cog_opts = CogOptions {
                        compression: comp,
                        bigtiff: bigtiff_mode,
                        overwrite: true,
                        force_pure_rust: overviews && !cog,
                        ..CogOptions::default()
                    };
                    let p = out_path.clone();
                    Some(
                        py.detach(move || build_cog_or_overviews(&p, &p, &cog_opts))
                            .map_err(|e| to_py_err(py, e))?,
                    )
                } else {
                    None
                };

                let py_rep = to_py_via_serde(py, &report)?;
                if let Ok(d) = py_rep.cast::<PyDict>() {
                    d.set_item("out_path", report.path.to_string_lossy().as_ref())?;
                    d.set_item("source", "wayback")?;
                    if let Some(cr) = cog_report {
                        d.set_item("cog", to_py_via_serde(py, &cr)?)?;
                    }
                }
                Ok(py_rep)
            }
            (ProviderSource::Wayback, PackFormat::Gpkg) => {
                let wb = self.get_wayback(py)?;
                let out_clone = out_path.clone();
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let releases = wb.fetch_releases(false).await?;
                    let rel =
                        select_wayback_release(&releases, target_date, policy, max_date_diff_days)?
                            .clone();
                    let xyz = aoi_to_xyz_tiles(&parsed_aoi, zoom)?;
                    if xyz.is_empty() {
                        return Err(CoreGehiError::no_data("AOI produced zero Wayback tiles"));
                    }
                    let mut raw_tiles = Vec::with_capacity(xyz.len());
                    for t in xyz {
                        let jpeg = wb.fetch_tile_jpeg(&rel, t).await?;
                        raw_tiles.push((t.x, t.y, jpeg));
                    }
                    let refs: Vec<(u32, u32, &[u8])> = raw_tiles
                        .iter()
                        .map(|(x, y, b)| (*x, *y, b.as_slice()))
                        .collect();
                    let layer = sanitize_layer_name(&format!(
                        "wayback_{}_{}",
                        rel.release_date.to_iso(),
                        rel.release_num
                    ));
                    let mut writer = GpkgRasterWriter::create(&out_clone, overwrite)?;
                    writer.add_layer(&layer, GpkgTileCrs::Epsg3857WebMercator, zoom, &refs)?;
                    writer.finish()
                })?;
                to_py_via_serde(py, &report)
            }
            (ProviderSource::Wayback, PackFormat::Mbtiles) => {
                let wb = self.get_wayback(py)?;
                let out_clone = out_path.clone();
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let releases = wb.fetch_releases(false).await?;
                    let rel =
                        select_wayback_release(&releases, target_date, policy, max_date_diff_days)?
                            .clone();
                    let xyz = aoi_to_xyz_tiles(&parsed_aoi, zoom)?;
                    if xyz.is_empty() {
                        return Err(CoreGehiError::no_data("AOI produced zero Wayback tiles"));
                    }
                    let mut raw_tiles = Vec::with_capacity(xyz.len());
                    for t in xyz {
                        let jpeg = wb.fetch_tile_jpeg(&rel, t).await?;
                        raw_tiles.push((t.x, t.y, jpeg));
                    }
                    let refs: Vec<(u32, u32, &[u8])> = raw_tiles
                        .iter()
                        .map(|(x, y, b)| (*x, *y, b.as_slice()))
                        .collect();
                    let mut writer = MbtilesWriter::create(
                        &out_clone,
                        MbtilesOptions {
                            name: rel.item_title.clone(),
                            format: None,
                            description: Some("Esri World Imagery Wayback".to_owned()),
                            overwrite,
                        },
                    )?;
                    writer.add_tiles(zoom, &refs)?;
                    writer.finish()
                })?;
                to_py_via_serde(py, &report)
            }
            (ProviderSource::All, _) => unreachable!(),
        }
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
        if resume && job_dir.is_none() {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input("resume=True requires job_dir to be specified"),
            ));
        }
        let pack_fmt = parse_pack_format(py, pack)?;

        let mut batch_tasks = Vec::new();
        for (idx, item_res) in tasks.try_iter()?.enumerate() {
            let item = item_res?;
            let dict = item.cast::<PyDict>().map_err(|_| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(format!(
                        "Batch task at index {idx} must be a dict"
                    )),
                )
            })?;

            let id: String = match dict.get_item("id")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => format!("task-{idx}"),
            };
            let aoi_obj = dict.get_item("aoi")?.ok_or_else(|| {
                to_py_err(
                    py,
                    CoreGehiError::invalid_input(format!(
                        "Batch task '{id}' missing required 'aoi'"
                    )),
                )
            })?;
            let zoom: u8 = dict
                .get_item("zoom")?
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input(format!(
                            "Batch task '{id}' missing required 'zoom'"
                        )),
                    )
                })?
                .extract()?;
            let out_path: PathBuf = dict
                .get_item("out_path")?
                .ok_or_else(|| {
                    to_py_err(
                        py,
                        CoreGehiError::invalid_input(format!(
                            "Batch task '{id}' missing required 'out_path'"
                        )),
                    )
                })?
                .extract()?;

            let overwrite: bool = match dict.get_item("overwrite")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => false,
            };

            let parsed_aoi = parse_aoi(py, &aoi_obj)?;
            let date_obj = dict.get_item("date")?;
            let target_date = parse_optional_date(py, date_obj.as_ref())?;
            let match_policy_str: String = match dict.get_item("match_policy")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => "on_or_before".to_owned(),
            };
            let policy = parse_match_policy(py, &match_policy_str)?;
            let fallback_levels: u8 = match dict.get_item("fallback_levels")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => 0,
            };
            let compression_str: String = match dict.get_item("compression")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => "jpeg_passthrough".to_owned(),
            };
            let jpeg_quality: u8 = match dict.get_item("jpeg_quality")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => 85,
            };
            let (comp, jpeg_passthrough) = parse_compression(py, &compression_str, jpeg_quality)?;
            let alpha: bool = match dict.get_item("alpha")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => false,
            };
            let clip_aoi: bool = match dict.get_item("clip_aoi")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => false,
            };
            let target_crs: Option<String> = match dict.get_item("target_crs")? {
                Some(v) if !v.is_none() => Some(v.extract()?),
                _ => None,
            };
            let max_tiles: Option<usize> = match dict.get_item("max_tiles")? {
                Some(v) if !v.is_none() => Some(v.extract()?),
                _ => None,
            };
            let preview_png: Option<PathBuf> = match dict.get_item("preview_png")? {
                Some(v) if !v.is_none() => Some(v.extract()?),
                _ => None,
            };
            let prov_obj = dict.get_item("provenance_json")?;
            let (write_provenance, provenance_path) = parse_provenance_arg(py, prov_obj.as_ref())?;
            let world_file: bool = match dict.get_item("world_file")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => false,
            };
            let resample_str: String = match dict.get_item("resample_mode")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => "nearest".to_owned(),
            };
            let resample = parse_resample_mode(py, &resample_str)?;
            let bigtiff_str: String = match dict.get_item("bigtiff")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => "auto".to_owned(),
            };
            let bigtiff_mode = parse_bigtiff(py, &bigtiff_str)?;
            let max_date_diff_days: Option<u32> = match dict.get_item("max_date_diff_days")? {
                Some(v) if !v.is_none() => Some(v.extract()?),
                _ => None,
            };
            let force_no_limit: bool = match dict.get_item("force_no_limit")? {
                Some(v) if !v.is_none() => v.extract()?,
                _ => false,
            };
            let max_raster_mb: Option<u64> = match dict.get_item("max_raster_mb")? {
                Some(v) if !v.is_none() => Some(v.extract()?),
                _ => None,
            };

            batch_tasks.push(BatchDownloadTask {
                id,
                aoi: parsed_aoi,
                zoom,
                out_path,
                options: DownloadOptions {
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                    fallback_levels,
                    resample_mode: resample,
                    compression: comp,
                    jpeg_passthrough: jpeg_passthrough && !overviews && !cog,
                    alpha,
                    clip_to_aoi: clip_aoi,
                    bigtiff: bigtiff_mode,
                    world_file,
                    preview_png,
                    write_provenance,
                    provenance_path,
                    target_crs,
                    max_tiles,
                    force_no_limit,
                    overwrite,
                    max_raster_bytes: max_raster_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
                    ..DownloadOptions::default()
                },
            });
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let callback_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
        let progress = build_progress_callback(
            py,
            progress_cb,
            Arc::clone(&cancel),
            Arc::clone(&callback_err),
        )?;
        let engine = self.get_engine(py)?;

        match pack_fmt {
            PackFormat::Tif => {
                let batch_opts = BatchOptions {
                    max_active_tasks: max_active_tasks.clamp(1, 32),
                    max_ram_bytes: max_ram_mb.max(1).saturating_mul(1024 * 1024),
                    job_dir,
                    retry_only_retryable,
                };
                let task_meta: Vec<(gehi_core::Compression, gehi_core::BigTiffMode)> = batch_tasks
                    .iter()
                    .map(|t| (t.options.compression, t.options.bigtiff))
                    .collect();
                let cancel_for_fut = Arc::clone(&cancel);
                let results = self.block_on_cancellable(py, cancel, callback_err, async move {
                    engine
                        .download_batch_with_options(
                            batch_tasks,
                            &batch_opts,
                            Some(cancel_for_fut),
                            progress,
                        )
                        .await
                })?;

                if overviews || cog {
                    for (res, (comp, bigtiff_mode)) in results.iter().zip(task_meta.iter()) {
                        if res.report.is_some() && res.out_path.is_file() {
                            let cog_opts = CogOptions {
                                compression: *comp,
                                bigtiff: *bigtiff_mode,
                                overwrite: true,
                                force_pure_rust: overviews && !cog,
                                ..CogOptions::default()
                            };
                            let p = res.out_path.clone();
                            py.detach(move || build_cog_or_overviews(&p, &p, &cog_opts))
                                .map_err(|e| to_py_err(py, e))?;
                        }
                    }
                }

                to_py_via_serde(py, &results)
            }
            PackFormat::Gpkg => {
                let batch_opts = BatchOptions {
                    max_active_tasks: max_active_tasks.clamp(1, 32),
                    max_ram_bytes: max_ram_mb.max(1).saturating_mul(1024 * 1024),
                    job_dir,
                    retry_only_retryable,
                };
                let groups: Vec<BatchGpkgGroup> = batch_tasks
                    .into_iter()
                    .map(|task| BatchGpkgGroup {
                        id: task.id.clone(),
                        out_path: task.out_path,
                        overwrite: task.options.overwrite,
                        layers: vec![BatchGpkgLayerSpec {
                            layer_name: sanitize_layer_name(&task.id),
                            aoi: task.aoi,
                            zoom: task.zoom,
                            resolve_opts: ResolveOptions {
                                target_date: task.options.target_date,
                                match_policy: task.options.match_policy,
                                max_date_diff_days: task.options.max_date_diff_days,
                                fallback_levels: task.options.fallback_levels,
                                max_tiles: task.options.max_tiles,
                            },
                            force_no_limit: task.options.force_no_limit,
                        }],
                    })
                    .collect();
                let cancel_for_fut = Arc::clone(&cancel);
                let results = self.block_on_cancellable(py, cancel, callback_err, async move {
                    engine
                        .download_batch_gpkg(groups, &batch_opts, Some(cancel_for_fut), progress)
                        .await
                })?;
                to_py_via_serde(py, &results)
            }
            PackFormat::Mbtiles => {
                let batch_opts = BatchOptions {
                    max_active_tasks: max_active_tasks.clamp(1, 32),
                    max_ram_bytes: max_ram_mb.max(1).saturating_mul(1024 * 1024),
                    job_dir,
                    retry_only_retryable,
                };
                let cancel_for_fut = Arc::clone(&cancel);
                let results = self.block_on_cancellable(py, cancel, callback_err, async move {
                    engine
                        .download_batch_mbtiles(
                            batch_tasks,
                            &batch_opts,
                            Some(cancel_for_fut),
                            progress,
                        )
                        .await
                })?;
                to_py_via_serde(py, &results)
            }
        }
    }

    // =========================================================================
    // Tier 2: Mid-Level API
    // =========================================================================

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

    /// Fetches (and optionally decodes into `(256, 256, 3)` uint8 NumPy arrays) a sequence of tile plans.
    #[pyo3(signature = (plans, decode=false))]
    fn fetch_tiles<'py>(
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
    ) -> PyResult<(Bound<'py, PyArray3<u8>>, Bound<'py, PyDict>)> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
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

    /// Renders a 256x256 Web Mercator (EPSG:3857) XYZ slippy tile as `(rgba_array, png_bytes, meta)`.
    #[pyo3(signature = (date, z, x, y, match_policy="on_or_before"))]
    fn render_xyz_tile<'py>(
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
    ) -> PyResult<Bound<'py, PyAny>> {
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, Some(date))?;
        let policy = parse_match_policy(py, match_policy)?;
        if let Some(ref tmpl) = format_template {
            validate_template_safety(py, tmpl)?;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let callback_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));
        let progress = build_progress_callback(
            py,
            progress_cb,
            Arc::clone(&cancel),
            Arc::clone(&callback_err),
        )?;
        let engine = self.get_engine(py)?;

        let use_default_tmpl = format_template
            .as_deref()
            .is_none_or(|t| t.trim() == "{z}/{col}/{row}.jpg");

        let report = if use_default_tmpl {
            let opts = DumpOptions {
                target_date,
                match_policy: policy,
                max_date_diff_days,
                fallback_levels,
                max_tiles,
                force_no_limit,
                write_manifest,
            };
            let cancel_for_fut = Arc::clone(&cancel);
            self.block_on_cancellable(py, cancel, callback_err, async move {
                engine
                    .dump_tiles(
                        &parsed_aoi,
                        zoom,
                        &out_dir,
                        &opts,
                        Some(cancel_for_fut),
                        progress,
                    )
                    .await
            })?
        } else {
            let tmpl = format_template.unwrap();
            let cancel_for_fut = Arc::clone(&cancel);
            self.block_on_cancellable(py, cancel, callback_err, async move {
                let started = Instant::now();
                let resolve_opts = ResolveOptions {
                    target_date,
                    match_policy: policy,
                    max_date_diff_days,
                    fallback_levels,
                    max_tiles: if force_no_limit { None } else { max_tiles },
                };
                let plans = engine
                    .resolve_tiles(&parsed_aoi, zoom, &resolve_opts)
                    .await?;
                if cancel_for_fut.load(Ordering::Relaxed) {
                    engine.flush().await?;
                    return Err(CoreGehiError::cancelled("Dump cancelled by caller"));
                }
                std::fs::create_dir_all(&out_dir)?;
                let fetched = engine.fetch_tiles(&plans, false).await?;

                let total_tiles = fetched.len();
                let mut written_tiles = 0usize;
                let mut cached_tiles = 0usize;
                let mut missing_tiles = 0usize;
                let mut bytes_written = 0u64;
                let mut manifest_entries = Vec::with_capacity(total_tiles);

                for item in &fetched {
                    if cancel_for_fut.load(Ordering::Relaxed) {
                        engine.flush().await?;
                        return Err(CoreGehiError::cancelled("Dump cancelled by caller"));
                    }
                    if let Some(ref jpeg) = item.jpeg_bytes {
                        let date_str = item
                            .actual_record
                            .as_ref()
                            .map(|r| r.packed_date.to_iso())
                            .unwrap_or_else(|| "unknown".to_owned());
                        let epoch_str = item
                            .actual_record
                            .as_ref()
                            .map(|r| r.epoch.to_string())
                            .unwrap_or_else(|| "0".to_owned());
                        let provider_str = item
                            .actual_record
                            .as_ref()
                            .map(|r| r.provider.to_string())
                            .unwrap_or_else(|| "0".to_owned());
                        let rendered = tmpl
                            .replace("{z}", &item.plan.target_tile.level.to_string())
                            .replace("{zoom}", &item.plan.target_tile.level.to_string())
                            .replace("{col}", &item.plan.target_tile.col.to_string())
                            .replace("{x}", &item.plan.target_tile.col.to_string())
                            .replace("{row}", &item.plan.target_tile.row.to_string())
                            .replace("{y}", &item.plan.target_tile.row.to_string())
                            .replace("{path}", &item.plan.target_tile.path)
                            .replace("{date}", &date_str)
                            .replace("{epoch}", &epoch_str)
                            .replace("{provider}", &provider_str);

                        let dest = out_dir.join(&rendered);
                        if let Some(parent) = dest.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&dest, jpeg)?;
                        written_tiles += 1;
                        if item.from_cache {
                            cached_tiles += 1;
                        }
                        bytes_written += jpeg.len() as u64;
                        manifest_entries.push(serde_json::json!({
                            "target_path": item.plan.target_tile.path,
                            "got_path": item.plan.got_tile.as_ref().map(|t| t.path.as_str()),
                            "row": item.plan.target_tile.row,
                            "col": item.plan.target_tile.col,
                            "level": item.plan.target_tile.level,
                            "date": item.actual_record.as_ref().map(|r| r.packed_date.to_iso()),
                            "epoch": item.actual_record.as_ref().map(|r| r.epoch),
                            "provider": item.actual_record.as_ref().map(|r| r.provider),
                            "file": rendered,
                        }));
                    } else {
                        missing_tiles += 1;
                    }
                }

                let manifest_path = if write_manifest {
                    let path = out_dir.join("manifest.json");
                    let manifest = serde_json::json!({
                        "tool": "gehi",
                        "version": env!("CARGO_PKG_VERSION"),
                        "zoom": zoom,
                        "total_tiles": total_tiles,
                        "written_tiles": written_tiles,
                        "missing_tiles": missing_tiles,
                        "tiles": manifest_entries,
                    });
                    std::fs::write(
                        &path,
                        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
                    )?;
                    Some(path)
                } else {
                    None
                };

                engine.flush().await?;
                Ok(DumpReport {
                    out_dir,
                    total_tiles,
                    written_tiles,
                    cached_tiles,
                    missing_tiles,
                    bytes_written,
                    manifest_path,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                })
            })?
        };
        to_py_via_serde(py, &report)
    }

    /// Loads or refreshes `dbRoot.v5` and returns its metadata dict.
    #[pyo3(signature = (force_refresh=false))]
    fn dbroot_info<'py>(
        &self,
        py: Python<'py>,
        force_refresh: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let info = self.block_on(py, async move { engine.dbroot_info(force_refresh).await })?;
        to_py_via_serde(py, &info)
    }

    /// Looks up a cached provider copyright string by `provider_id` (requires `dbRoot` to be loaded).
    fn provider_copyright(&self, py: Python<'_>, provider_id: u32) -> PyResult<Option<String>> {
        let engine = self.get_engine(py)?;
        Ok(engine.provider_copyright(provider_id))
    }

    // =========================================================================
    // Tier 3: Low-Level API
    // =========================================================================

    /// Fetches, decrypts, decompresses, and parses a single `qp-*` quadtree packet.
    fn get_packet<'py>(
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

    /// Returns a snapshot of cumulative engine, BFS, tile, and egress metrics.
    fn metrics<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let m = engine.metrics();
        to_py_via_serde(py, &m)
    }

    /// Returns L1/L2/L3 cache statistics.
    fn cache_stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let stats = self.block_on(py, async move { engine.cache_stats().await })?;
        to_py_via_serde(py, &stats)
    }

    /// Prunes persistent cache entries down to at most `max_bytes`.
    fn cache_prune<'py>(&self, py: Python<'py>, max_bytes: u64) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let report = self.block_on(py, async move { engine.cache_prune(max_bytes).await })?;
        to_py_via_serde(py, &report)
    }

    /// Clears cache tiers (`"all"`, `"dbroot"`, `"packets"`, `"tiles"`, or `"negative"`).
    #[pyo3(signature = (scope="all"))]
    fn cache_clear(&self, py: Python<'_>, scope: &str) -> PyResult<()> {
        let clear_scope = parse_clear_scope(py, scope)?;
        let engine = self.get_engine(py)?;
        self.block_on(py, async move { engine.cache_clear(clear_scope).await })
    }

    /// Flushes any pending buffered SQLite WAL writes cleanly to disk.
    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        let engine = self.get_engine(py)?;
        self.block_on(py, async move { engine.flush().await })
    }
}
