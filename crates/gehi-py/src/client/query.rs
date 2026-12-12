use super::PyClient;
use std::collections::BTreeSet;
use std::path::PathBuf;

use gehi_core::provider::{ImagerySource as ProviderSource, aoi_to_xyz_tiles};
use gehi_core::{
    AvailabilityOptions, CatalogEntry, CatalogFeatureSummary, CatalogOptions, CatalogReport,
    DownloadOptions, GehiError as CoreGehiError, ImagerySource as CatalogSource,
    compile_from_catalog_csv as core_compile_from_catalog_csv,
    compile_selection as core_compile_selection,
};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use crate::errors::to_py_err;
use crate::types::{
    batch_task_to_py, bbox_to_py, parse_aoi, parse_compression, parse_feature_specs,
    parse_match_policy, parse_optional_date, parse_selection_rules, parse_source, py_to_json_value,
    to_py_via_serde,
};

impl PyClient {
    pub(super) fn doctor_impl<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let engine = self.get_engine(py)?;
        let report = self.block_on(py, async move { engine.doctor().await })?;
        to_py_via_serde(py, &report)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn query_point_impl<'py>(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn query_availability_impl<'py>(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn query_catalog_impl<'py>(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn compile_selection_impl<'py>(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn compile_from_catalog_csv_impl<'py>(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_impl<'py>(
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
        let parsed_aoi = parse_aoi(py, aoi)?;
        let target_date = parse_optional_date(py, date)?;
        let policy = parse_match_policy(py, match_policy)?;
        let src = parse_source(py, source)?;

        match src {
            ProviderSource::Wayback => {
                let wb = self.get_wayback(py)?;
                let eng_cfg = self.get_engine(py)?.config().clone();
                let eff_max = if force_no_limit {
                    None
                } else {
                    max_tiles.or(eng_cfg.default_max_tiles)
                };
                let plan = self.block_on(py, async move {
                    wb.plan_download(
                        &parsed_aoi,
                        zoom,
                        target_date,
                        policy,
                        max_date_diff_days,
                        eff_max,
                    )
                    .await
                })?;
                to_py_via_serde(py, &plan)
            }
            ProviderSource::Google => {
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
            ProviderSource::All => Err(to_py_err(
                py,
                CoreGehiError::invalid_input(
                    "plan() requires a single source ('google' or 'wayback'), not 'all'",
                ),
            )),
        }
    }
}
