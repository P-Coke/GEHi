use super::{PyClient, sanitize_layer_name, select_wayback_release};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gehi_core::export::{
    CogOptions, build_cog_or_overviews, pack_google_gpkg, pack_google_mbtiles, pack_wayback_gpkg,
    pack_wayback_mbtiles,
};
use gehi_core::provider::ImagerySource as ProviderSource;
use gehi_core::{
    AvailabilityOptions, BatchDownloadTask, BatchGpkgGroup, BatchGpkgLayerSpec, BatchOptions,
    DownloadOptions, DumpOptions, DumpReport, GehiError as CoreGehiError, ResolveOptions,
};
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::errors::to_py_err;
use crate::types::{
    PackFormat, build_progress_callback, parse_aoi, parse_bigtiff, parse_compression,
    parse_match_policy, parse_optional_date, parse_pack_format, parse_provenance_arg,
    parse_resample_mode, parse_source, to_py_via_serde, validate_template_safety,
};

impl PyClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn download_geotiff_impl<'py>(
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
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, Some(date))?;
        let policy = parse_match_policy(py, match_policy)?;
        let (comp, jpeg_passthrough) = parse_compression(py, compression, jpeg_quality)?;
        let resample = parse_resample_mode(py, resample_mode)?;
        let bigtiff_mode = parse_bigtiff(py, bigtiff)?;
        let (write_provenance, provenance_path) = parse_provenance_arg(py, provenance_json)?;
        let (write_stac, stac_path_opt) = parse_provenance_arg(py, stac_json)?;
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

                let stac_written = if write_stac || stac_path_opt.is_some() {
                    let stac_dest = stac_path_opt
                        .clone()
                        .unwrap_or_else(|| report.out_path.with_extension("stac.json"));
                    let item_id = report
                        .out_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gehi_item");
                    let item_in = gehi_core::export::StacItemInput::from_download_report(
                        item_id, &report, cog,
                    );
                    let rep = gehi_core::export::write_stac_item(&item_in, &stac_dest, overwrite)
                        .map_err(|e| to_py_err(py, e))?;
                    Some(rep.path)
                } else {
                    None
                };

                let py_rep = to_py_via_serde(py, &report)?;
                if let Ok(d) = py_rep.cast::<PyDict>() {
                    if let Some(cr) = cog_report {
                        d.set_item("cog", to_py_via_serde(py, &cr)?)?;
                    }
                    if let Some(sp) = stac_written {
                        d.set_item("stac_path", sp.to_string_lossy().as_ref())?;
                    }
                }
                Ok(py_rep)
            }
            (ProviderSource::Google, PackFormat::Gpkg) => {
                let engine = self.get_engine(py)?;
                let out_clone = out_path.clone();
                let label = target_date
                    .map(|d| d.to_iso())
                    .unwrap_or_else(|| "latest".to_owned());
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let specs = [(label, target_date)];
                    pack_google_gpkg(
                        &engine,
                        &parsed_aoi,
                        zoom,
                        &specs,
                        policy,
                        max_date_diff_days,
                        fallback_levels,
                        max_tiles,
                        &out_clone,
                        overwrite,
                    )
                    .await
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
                    let resolve_opts = ResolveOptions {
                        target_date: Some(eff_date),
                        match_policy: policy,
                        max_date_diff_days,
                        fallback_levels,
                        max_tiles,
                    };
                    let name = format!("gehi_{}", eff_date.to_iso());
                    pack_google_mbtiles(
                        engine,
                        &parsed_aoi,
                        zoom,
                        &resolve_opts,
                        &name,
                        &out_clone,
                        overwrite,
                    )
                    .await
                })?;
                to_py_via_serde(py, &report)
            }
            (ProviderSource::Wayback, PackFormat::Tif) => {
                let wb = self.get_wayback(py)?;
                let eng_cfg = self.get_engine(py)?.config().clone();
                let out_clone = out_path.clone();
                let wb_opts = gehi_core::provider::WaybackDownloadOptions {
                    compression: comp,
                    jpeg_passthrough: jpeg_passthrough && !overviews && !cog,
                    alpha,
                    clip_aoi,
                    bigtiff: bigtiff_mode,
                    world_file,
                    preview_png,
                    write_provenance,
                    provenance_path,
                    target_crs,
                    gdalwarp_bin: eng_cfg.gdalwarp_bin.clone(),
                    max_raster_bytes: max_raster_mb
                        .map(|mb| mb.saturating_mul(1024 * 1024))
                        .unwrap_or(eng_cfg.max_raster_bytes),
                    overwrite,
                    ..gehi_core::provider::WaybackDownloadOptions::default()
                };
                let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                    let releases = wb.fetch_releases(false).await?;
                    let rel =
                        select_wayback_release(&releases, target_date, policy, max_date_diff_days)?
                            .clone();
                    wb.download_geotiff_with_options(&parsed_aoi, zoom, &rel, &out_clone, &wb_opts)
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

                let stac_written = if write_stac || stac_path_opt.is_some() {
                    let stac_dest = stac_path_opt
                        .clone()
                        .unwrap_or_else(|| report.path.with_extension("stac.json"));
                    let item_id = report
                        .path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gehi_wayback_item");
                    let item_in = gehi_core::export::StacItemInput::from_wayback_report(
                        item_id, &report, cog,
                    );
                    let rep = gehi_core::export::write_stac_item(&item_in, &stac_dest, overwrite)
                        .map_err(|e| to_py_err(py, e))?;
                    Some(rep.path)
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
                    if let Some(sp) = stac_written {
                        d.set_item("stac_path", sp.to_string_lossy().as_ref())?;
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
                    pack_wayback_gpkg(
                        &wb,
                        &parsed_aoi,
                        zoom,
                        &[&rel],
                        &out_clone,
                        overwrite,
                        false,
                    )
                    .await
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
                    pack_wayback_mbtiles(
                        &wb,
                        &parsed_aoi,
                        zoom,
                        &rel,
                        &rel.item_title,
                        &out_clone,
                        overwrite,
                        false,
                    )
                    .await
                })?;
                to_py_via_serde(py, &report)
            }
            (ProviderSource::All, _) => unreachable!(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn download_batch_impl<'py>(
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

            let task_source = match dict.get_item("source")? {
                Some(v) if !v.is_none() => match parse_source(py, v.extract::<String>()?.as_str())?
                {
                    ProviderSource::Wayback => gehi_core::ImagerySource::EsriWayback,
                    ProviderSource::Google => gehi_core::ImagerySource::GoogleEarth,
                    ProviderSource::All => gehi_core::ImagerySource::All,
                },
                _ => gehi_core::ImagerySource::GoogleEarth,
            };

            batch_tasks.push(BatchDownloadTask {
                id,
                aoi: parsed_aoi,
                zoom,
                out_path,
                source: task_source,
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
                let has_wayback = batch_tasks
                    .iter()
                    .any(|t| t.source == gehi_core::ImagerySource::EsriWayback);
                if !has_wayback {
                    let batch_opts = BatchOptions {
                        max_active_tasks: max_active_tasks.clamp(1, 32),
                        max_ram_bytes: max_ram_mb.max(1).saturating_mul(1024 * 1024),
                        job_dir,
                        retry_only_retryable,
                    };
                    let task_meta: Vec<(gehi_core::Compression, gehi_core::BigTiffMode)> =
                        batch_tasks
                            .iter()
                            .map(|t| (t.options.compression, t.options.bigtiff))
                            .collect();
                    let cancel_for_fut = Arc::clone(&cancel);
                    let results =
                        self.block_on_cancellable(py, cancel, callback_err, async move {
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

                    return to_py_via_serde(py, &results);
                }

                // Mixed or pure-Wayback GeoTIFF batch: dispatch Google and Wayback tasks by
                // task.source while preserving input order and sharing JobLedger / overviews / COG.
                let total_tasks = batch_tasks.len();
                let mut google_indices = Vec::new();
                let mut google_tasks = Vec::new();
                let mut wayback_indices = Vec::new();
                let mut wayback_tasks = Vec::new();
                let task_meta: Vec<(gehi_core::Compression, gehi_core::BigTiffMode)> = batch_tasks
                    .iter()
                    .map(|t| (t.options.compression, t.options.bigtiff))
                    .collect();
                for (idx, task) in batch_tasks.into_iter().enumerate() {
                    if task.source == gehi_core::ImagerySource::EsriWayback {
                        wayback_indices.push(idx);
                        wayback_tasks.push(task);
                    } else {
                        google_indices.push(idx);
                        google_tasks.push(task);
                    }
                }

                let wb = self.get_wayback(py)?;
                let eng_cfg = engine.config().clone();
                let job_dir_wb = job_dir.clone();
                let max_conc = max_active_tasks.clamp(1, 32);
                let batch_opts = BatchOptions {
                    max_active_tasks: max_conc,
                    max_ram_bytes: max_ram_mb.max(1).saturating_mul(1024 * 1024),
                    job_dir,
                    retry_only_retryable,
                };
                let cancel_for_fut = Arc::clone(&cancel);

                let merged_json: Vec<serde_json::Value> =
                    self.block_on_cancellable(py, cancel, callback_err, async move {
                        let mut ordered: Vec<Option<serde_json::Value>> = vec![None; total_tasks];

                        if !google_tasks.is_empty() {
                            let g_res = engine
                                .download_batch_with_options(
                                    google_tasks,
                                    &batch_opts,
                                    Some(Arc::clone(&cancel_for_fut)),
                                    progress,
                                )
                                .await?;
                            for (orig_idx, item) in google_indices.into_iter().zip(g_res) {
                                let mut v = serde_json::to_value(&item).map_err(|e| {
                                    CoreGehiError::io(format!(
                                        "Failed to serialize batch result: {e}"
                                    ))
                                })?;
                                if let Some(obj) = v.as_object_mut() {
                                    obj.insert(
                                        "source".to_owned(),
                                        serde_json::Value::String("google".to_owned()),
                                    );
                                }
                                ordered[orig_idx] = Some(v);
                            }
                        }

                        if !wayback_tasks.is_empty() {
                            let mut ledger = match job_dir_wb.as_ref() {
                                Some(dir) => Some(gehi_core::JobLedger::open(dir)?),
                                None => None,
                            };
                            let mut pending = Vec::new();
                            for (orig_idx, task) in wayback_indices.into_iter().zip(wayback_tasks) {
                                if let Some(ref led) = ledger
                                    && let Some(prev) = led.get(&task.id)
                                {
                                    if prev.status == gehi_core::TaskLedgerStatus::Done
                                        && std::fs::metadata(&task.out_path)
                                            .is_ok_and(|m| m.len() > 0)
                                    {
                                        ordered[orig_idx] = Some(serde_json::json!({
                                            "id": task.id,
                                            "source": "wayback",
                                            "out_path": task.out_path,
                                            "report": serde_json::Value::Null,
                                            "error": serde_json::Value::Null,
                                        }));
                                        continue;
                                    }
                                    if retry_only_retryable
                                        && prev.status == gehi_core::TaskLedgerStatus::Failed
                                        && !prev.retryable
                                    {
                                        let err = CoreGehiError::invalid_input(
                                            prev.error_message.clone().unwrap_or_else(|| {
                                                "Skipped non-retryable failed task".to_owned()
                                            }),
                                        );
                                        ordered[orig_idx] = Some(serde_json::json!({
                                            "id": task.id,
                                            "source": "wayback",
                                            "out_path": task.out_path,
                                            "report": serde_json::Value::Null,
                                            "error": err,
                                        }));
                                        continue;
                                    }
                                }
                                pending.push((orig_idx, task));
                            }

                            if !pending.is_empty() {
                                let releases = wb.fetch_releases(false).await?;
                                let mut runnable = Vec::new();
                                let mut prefetch_reqs = Vec::new();
                                for (orig_idx, task) in pending {
                                    match select_wayback_release(
                                        &releases,
                                        task.options.target_date,
                                        task.options.match_policy,
                                        task.options.max_date_diff_days,
                                    ) {
                                        Ok(rel) => {
                                            let z =
                                                task.zoom.min(gehi_core::provider::WAYBACK_MAX_ZOOM);
                                            if let Ok(tiles) =
                                                gehi_core::provider::aoi_to_xyz_tiles(&task.aoi, z)
                                            {
                                                for tile in tiles {
                                                    prefetch_reqs.push((rel.clone(), tile));
                                                }
                                            }
                                            runnable.push((orig_idx, task, rel.clone()));
                                        }
                                        Err(err) => {
                                            if let Some(ref mut led) = ledger {
                                                let _ = led.record(gehi_core::JobLedgerEntry {
                                                    task_id: task.id.clone(),
                                                    status: gehi_core::TaskLedgerStatus::Failed,
                                                    out_path: task.out_path.clone(),
                                                    error_code: Some(err.code),
                                                    error_message: Some(err.message.clone()),
                                                    retryable: err.retryable,
                                                    provenance: None,
                                                    updated_at_utc: String::new(),
                                                });
                                            }
                                            ordered[orig_idx] = Some(serde_json::json!({
                                                "id": task.id,
                                                "source": "wayback",
                                                "out_path": task.out_path,
                                                "report": serde_json::Value::Null,
                                                "error": err,
                                            }));
                                        }
                                    }
                                }

                                if !runnable.is_empty() {
                                    let prefetched = Arc::new(
                                        wb.fetch_unique_tiles_map(&prefetch_reqs, true).await?,
                                    );
                                    let mut js = tokio::task::JoinSet::new();
                                    let mut iter = runnable.into_iter();
                                    let spawn_wb = |js: &mut tokio::task::JoinSet<_>,
                                                    orig_idx: usize,
                                                    task: BatchDownloadTask,
                                                    rel: gehi_core::provider::WaybackRelease| {
                                        let wb = Arc::clone(&wb);
                                        let prefetched = Arc::clone(&prefetched);
                                        let gdalwarp_bin = eng_cfg.gdalwarp_bin.clone();
                                        let default_max = eng_cfg.max_raster_bytes;
                                        js.spawn(async move {
                                            let wb_opts = gehi_core::provider::WaybackDownloadOptions {
                                                compression: task.options.compression,
                                                jpeg_passthrough: task.options.jpeg_passthrough,
                                                alpha: task.options.alpha,
                                                clip_aoi: task.options.clip_to_aoi,
                                                bigtiff: task.options.bigtiff,
                                                world_file: task.options.world_file,
                                                preview_png: task.options.preview_png.clone(),
                                                preview_max_edge: task.options.preview_max_edge,
                                                write_provenance: task.options.write_provenance,
                                                provenance_path: task.options.provenance_path.clone(),
                                                target_crs: task.options.target_crs.clone(),
                                                gdalwarp_bin,
                                                max_raster_bytes: task
                                                    .options
                                                    .max_raster_bytes
                                                    .unwrap_or(default_max),
                                                overwrite: task.options.overwrite,
                                            };
                                            let res = wb
                                                .download_geotiff_with_prefetched(
                                                    &task.aoi,
                                                    task.zoom
                                                        .min(gehi_core::provider::WAYBACK_MAX_ZOOM),
                                                    &rel,
                                                    &task.out_path,
                                                    &wb_opts,
                                                    Some(&prefetched),
                                                )
                                                .await;
                                            (orig_idx, task.id, task.out_path, res)
                                        });
                                    };

                                    for _ in 0..max_conc {
                                        if let Some((oi, t, r)) = iter.next() {
                                            spawn_wb(&mut js, oi, t, r);
                                        }
                                    }

                                    while let Some(joined) = js.join_next().await {
                                        if let Some((oi, t, r)) = iter.next() {
                                            spawn_wb(&mut js, oi, t, r);
                                        }
                                        let (orig_idx, task_id, out_path, outcome) =
                                            joined.map_err(|e| {
                                                CoreGehiError::io(format!(
                                                    "Wayback batch task join failure: {e}"
                                                ))
                                            })?;
                                        match outcome {
                                            Ok(wrep) => {
                                                if let Some(ref mut led) = ledger {
                                                    let _ = led.record(gehi_core::JobLedgerEntry {
                                                        task_id: task_id.clone(),
                                                        status: gehi_core::TaskLedgerStatus::Done,
                                                        out_path: out_path.clone(),
                                                        error_code: None,
                                                        error_message: None,
                                                        retryable: false,
                                                        provenance: None,
                                                        updated_at_utc: String::new(),
                                                    });
                                                }
                                                ordered[orig_idx] = Some(serde_json::json!({
                                                    "id": task_id,
                                                    "source": "wayback",
                                                    "out_path": out_path,
                                                    "report": wrep,
                                                    "error": serde_json::Value::Null,
                                                }));
                                            }
                                            Err(err) => {
                                                if let Some(ref mut led) = ledger {
                                                    let _ = led.record(gehi_core::JobLedgerEntry {
                                                        task_id: task_id.clone(),
                                                        status: gehi_core::TaskLedgerStatus::Failed,
                                                        out_path: out_path.clone(),
                                                        error_code: Some(err.code),
                                                        error_message: Some(err.message.clone()),
                                                        retryable: err.retryable,
                                                        provenance: None,
                                                        updated_at_utc: String::new(),
                                                    });
                                                }
                                                ordered[orig_idx] = Some(serde_json::json!({
                                                    "id": task_id,
                                                    "source": "wayback",
                                                    "out_path": out_path,
                                                    "report": serde_json::Value::Null,
                                                    "error": err,
                                                }));
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(ref led) = ledger {
                                let _ = led.write_failure_reports();
                            }
                        }

                        Ok(ordered.into_iter().flatten().collect())
                    })?;

                if overviews || cog {
                    for (item, (comp, bigtiff_mode)) in merged_json.iter().zip(task_meta.iter()) {
                        let has_err = item.get("error").is_some_and(|v| !v.is_null());
                        let has_rep = item.get("report").is_some_and(|v| !v.is_null());
                        if !has_err
                            && has_rep
                            && let Some(p_str) = item.get("out_path").and_then(|v| v.as_str())
                        {
                            let p = PathBuf::from(p_str);
                            if p.is_file() {
                                let cog_opts = CogOptions {
                                    compression: *comp,
                                    bigtiff: *bigtiff_mode,
                                    overwrite: true,
                                    force_pure_rust: overviews && !cog,
                                    ..CogOptions::default()
                                };
                                py.detach(move || build_cog_or_overviews(&p, &p, &cog_opts))
                                    .map_err(|e| to_py_err(py, e))?;
                            }
                        }
                    }
                }

                to_py_via_serde(py, &merged_json)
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dump_tiles_impl<'py>(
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
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, Some(date))?;
        let policy = parse_match_policy(py, match_policy)?;
        let src = parse_source(py, source)?;
        if let Some(ref tmpl) = format_template {
            validate_template_safety(py, tmpl)?;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let callback_err: Arc<Mutex<Option<PyErr>>> = Arc::new(Mutex::new(None));

        if src == ProviderSource::All {
            return Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "dump_tiles() requires a single source ('google' or 'wayback'), not 'all'",
                ),
            ));
        }

        if src == ProviderSource::Wayback {
            let wb = self.get_wayback(py)?;
            let eng_cfg = self.get_engine(py)?.config().clone();
            let eff_max = if force_no_limit {
                None
            } else {
                max_tiles.or(eng_cfg.default_max_tiles)
            };
            let report = self.block_on_cancellable(py, cancel, callback_err, async move {
                let releases = wb.fetch_releases(false).await?;
                let rel =
                    select_wayback_release(&releases, target_date, policy, max_date_diff_days)?
                        .clone();
                wb.dump_tiles(
                    &parsed_aoi,
                    zoom,
                    &rel,
                    &out_dir,
                    format_template.as_deref(),
                    write_manifest,
                    eff_max,
                )
                .await
            })?;
            return to_py_via_serde(py, &report);
        }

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
}
