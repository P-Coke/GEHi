use crate::routes::{ApiError, ParsedDateSpec, parse_policy_opt};
use crate::state::{JobRecord, JobSnapshot, JobSseEvent, JobStatus, ServerState};
use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream};
use gehi_core::export::{
    CogOptions, StacItemInput, build_cog_or_overviews, pack_google_gpkg, pack_google_mbtiles,
    write_stac_item,
};
use gehi_core::provider::{WAYBACK_MAX_ZOOM, WaybackDownloadOptions, WaybackTileQuery};
use gehi_core::vector::read_features;
use gehi_core::{
    Aoi, BBox, BatchDownloadTask, BatchOptions, CatalogOptions, Compression, DownloadOptions,
    FeatureSpec, GehiError, ImagerySource, PackedDate, ProgressCallback, ProgressEvent,
    ProgressPhase, ResampleMode, ResolveOptions, Result,
};
use serde::Deserialize;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast;

/// Flexible AOI specification accepted by `/api/plan`, `/api/jobs/download`, and `/api/jobs/batch`.
#[derive(Debug, Clone, Deserialize)]
pub struct AoiInputSpec {
    pub bbox: Option<String>,
    pub wkt: Option<String>,
    pub geojson: Option<serde_json::Value>,
    pub aoi_path: Option<PathBuf>,
}

impl AoiInputSpec {
    pub fn into_aoi(self) -> Result<Aoi> {
        if let Some(ref b) = self.bbox
            && !b.trim().is_empty()
        {
            return Ok(Aoi::from_bbox(BBox::parse_str(b)?));
        }
        if let Some(ref w) = self.wkt
            && !w.trim().is_empty()
        {
            return Aoi::from_wkt_str(w);
        }
        if let Some(val) = self.geojson {
            let text = serde_json::to_string(&val)
                .map_err(|e| GehiError::invalid_input(format!("Invalid GeoJSON value: {e}")))?;
            return Aoi::from_geojson_str(&text);
        }
        if let Some(path) = self.aoi_path {
            return Aoi::from_file(path);
        }
        Err(GehiError::invalid_input(
            "Missing AOI: provide one of bbox, wkt, geojson, or aoi_path",
        ))
    }
}

fn parse_compression(raw: Option<&str>, jpeg_quality: u8) -> Result<(Compression, bool)> {
    Compression::parse_with_passthrough(raw.unwrap_or("jpeg-passthrough"), jpeg_quality)
}

fn parse_single_source(raw: Option<&str>, endpoint: &str) -> Result<ImagerySource> {
    let parsed = ImagerySource::parse_str(raw.unwrap_or("google"))?;
    if parsed == ImagerySource::All {
        return Err(GehiError::invalid_input(format!(
            "Source 'all' is not supported for {endpoint}; expected 'google' or 'wayback'"
        )));
    }
    Ok(parsed)
}

/// Runs `fut` while listening to `job.cancel` / `job.cancel_notify` without missed-wakeup races.
async fn run_cancellable<T, F>(job: &JobRecord, fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    let notified = job.cancel_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if job.cancel.load(Ordering::SeqCst) {
        return Err(GehiError::cancelled("Job cancelled by client"));
    }
    tokio::select! {
        biased;
        _ = notified => Err(GehiError::cancelled("Job cancelled by client")),
        res = fut => res,
    }
}

#[derive(Debug, Deserialize)]
pub struct PlanRequest {
    #[serde(flatten)]
    pub aoi: AoiInputSpec,
    pub zoom: u8,
    pub source: Option<String>,
    pub date: Option<String>,
    pub match_policy: Option<String>,
    pub fallback_levels: Option<u8>,
    pub max_tiles: Option<usize>,
    pub max_date_diff_days: Option<u32>,
    pub force_no_limit: Option<bool>,
    pub compression: Option<String>,
    pub alpha: Option<bool>,
    pub clip_aoi: Option<bool>,
    pub target_crs: Option<String>,
}

/// `POST /api/plan` — zero-imagery-HTTP download budget & coverage planner.
pub async fn post_plan(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<PlanRequest>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);
    let aoi = req.aoi.into_aoi()?;
    let source = parse_single_source(req.source.as_deref(), "/api/plan")?;
    let date_spec = ParsedDateSpec::parse_str(req.date.as_deref().unwrap_or("latest"))?;
    let match_policy = parse_policy_opt(req.match_policy.as_deref())?;
    let runtime = state.runtime();

    if source == ImagerySource::EsriWayback {
        let wz = req.zoom.min(WAYBACK_MAX_ZOOM);
        let wb_query = WaybackTileQuery {
            release_num: date_spec.as_release_num(),
            target_date: date_spec.as_date(),
            match_policy,
            max_date_diff_days: req.max_date_diff_days,
        };
        let plan = runtime
            .wayback
            .plan_download_with_query(
                &aoi,
                wz,
                &wb_query,
                if req.force_no_limit.unwrap_or(false) {
                    None
                } else {
                    req.max_tiles
                },
            )
            .await?;
        return Ok(Json(serde_json::json!({ "ok": true, "plan": plan })));
    }

    let (compression, jpeg_passthrough) = parse_compression(req.compression.as_deref(), 85)?;
    let opts = DownloadOptions {
        target_date: date_spec.as_date(),
        match_policy,
        fallback_levels: req.fallback_levels.unwrap_or(0).min(8),
        compression,
        jpeg_passthrough,
        alpha: req.alpha.unwrap_or(false),
        clip_to_aoi: req.clip_aoi.unwrap_or(false),
        target_crs: req.target_crs,
        max_tiles: req.max_tiles,
        max_date_diff_days: req.max_date_diff_days,
        force_no_limit: req.force_no_limit.unwrap_or(false),
        ..DownloadOptions::default()
    };

    let plan = runtime.engine.plan_download(&aoi, req.zoom, &opts).await?;
    Ok(Json(serde_json::json!({ "ok": true, "plan": plan })))
}

#[derive(Debug, Deserialize)]
pub struct DownloadJobRequest {
    #[serde(flatten)]
    pub aoi: AoiInputSpec,
    pub zoom: u8,
    pub out_path: PathBuf,
    pub source: Option<String>,
    pub date: Option<String>,
    pub match_policy: Option<String>,
    pub fallback_levels: Option<u8>,
    pub compression: Option<String>,
    pub jpeg_quality: Option<u8>,
    pub alpha: Option<bool>,
    pub clip_aoi: Option<bool>,
    pub target_crs: Option<String>,
    pub max_tiles: Option<usize>,
    pub max_date_diff_days: Option<u32>,
    pub force_no_limit: Option<bool>,
    pub overwrite: Option<bool>,
    pub world_file: Option<bool>,
    pub provenance_json: Option<bool>,
    pub stac_json: Option<bool>,
    pub pack: Option<String>,
    pub overviews: Option<bool>,
    pub cog: Option<bool>,
}

/// `POST /api/jobs/download` — launches an asynchronous export job and returns `{ job_id }`.
pub async fn post_download_job(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<DownloadJobRequest>,
) -> std::result::Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);
    let aoi = req.aoi.into_aoi()?;
    let source = parse_single_source(req.source.as_deref(), "/api/jobs/download")?;
    let date_spec = ParsedDateSpec::parse_str(req.date.as_deref().unwrap_or("latest"))?;
    let match_policy = parse_policy_opt(req.match_policy.as_deref())?;
    let (compression, jpeg_passthrough) =
        parse_compression(req.compression.as_deref(), req.jpeg_quality.unwrap_or(85))?;
    let pack = req
        .pack
        .as_deref()
        .unwrap_or("tif")
        .trim()
        .to_ascii_lowercase();

    let job = state.jobs.create("download");
    let job_id = job.id.clone();
    let runtime = state.runtime();

    tokio::spawn(async move {
        let cancel = Arc::clone(&job.cancel);
        let job_cb = Arc::clone(&job);
        let progress_cb: ProgressCallback = Arc::new(move |ev: ProgressEvent| {
            job_cb.emit_progress(ev);
        });

        let outcome: Result<serde_json::Value> = run_cancellable(&job, async {
            let want_overviews = req.overviews.unwrap_or(false);
            let want_cog = req.cog.unwrap_or(false);
            let want_stac = req.stac_json.unwrap_or(false);
            let overwrite = req.overwrite.unwrap_or(false);

            if source == ImagerySource::EsriWayback {
                let wz = req.zoom.min(WAYBACK_MAX_ZOOM);
                let release = runtime
                    .wayback
                    .resolve_release_spec(
                        date_spec.as_release_num(),
                        date_spec.as_date(),
                        match_policy,
                        req.max_date_diff_days,
                    )
                    .await?;
                let wb_opts = WaybackDownloadOptions {
                    compression,
                    jpeg_passthrough: jpeg_passthrough && !want_overviews && !want_cog,
                    alpha: req.alpha.unwrap_or(false),
                    clip_aoi: req.clip_aoi.unwrap_or(false),
                    world_file: req.world_file.unwrap_or(false),
                    write_provenance: req.provenance_json.unwrap_or(false),
                    target_crs: req.target_crs.clone(),
                    overwrite,
                    ..WaybackDownloadOptions::default()
                };
                let report = runtime
                    .wayback
                    .download_geotiff_with_options(&aoi, wz, &release, &req.out_path, &wb_opts)
                    .await?;

                let cog_report = if want_overviews || want_cog {
                    let out_p = req.out_path.clone();
                    let cog_opts = CogOptions {
                        compression,
                        overwrite: true,
                        force_pure_rust: want_overviews && !want_cog,
                        ..CogOptions::default()
                    };
                    Some(
                        tokio::task::spawn_blocking(move || {
                            build_cog_or_overviews(&out_p, &out_p, &cog_opts)
                        })
                        .await
                        .map_err(|e| GehiError::io(format!("COG task join error: {e}")))??,
                    )
                } else {
                    None
                };

                let stac_path = if want_stac {
                    let stac_dest = report.path.with_extension("stac.json");
                    let item_id = report
                        .path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("gehi_wayback_item");
                    let item_in = StacItemInput::from_wayback_report(item_id, &report, want_cog);
                    let stac_rep = write_stac_item(&item_in, &stac_dest, overwrite)?;
                    Some(stac_rep.path)
                } else {
                    None
                };

                let mut val = serde_json::to_value(report)
                    .map_err(|e| GehiError::io(format!("Serialize report failed: {e}")))?;
                if let Some(obj) = val.as_object_mut() {
                    if let Some(cr) = cog_report {
                        obj.insert(
                            "cog".to_owned(),
                            serde_json::to_value(cr).map_err(|e| {
                                GehiError::io(format!("Serialize COG report failed: {e}"))
                            })?,
                        );
                    }
                    if let Some(sp) = stac_path {
                        obj.insert("stac_path".to_owned(), serde_json::json!(sp));
                    }
                }
                return Ok(val);
            }

            let opts = DownloadOptions {
                target_date: date_spec.as_date(),
                match_policy,
                fallback_levels: req.fallback_levels.unwrap_or(0).min(8),
                compression,
                jpeg_passthrough: jpeg_passthrough && !want_overviews && !want_cog,
                alpha: req.alpha.unwrap_or(false),
                clip_to_aoi: req.clip_aoi.unwrap_or(false),
                target_crs: req.target_crs.clone(),
                max_tiles: req.max_tiles,
                max_date_diff_days: req.max_date_diff_days,
                force_no_limit: req.force_no_limit.unwrap_or(false),
                overwrite,
                world_file: req.world_file.unwrap_or(false),
                write_provenance: req.provenance_json.unwrap_or(false),
                resample_mode: ResampleMode::Nearest,
                ..DownloadOptions::default()
            };

            match pack.as_str() {
                "gpkg" => {
                    let date_label = date_spec.cache_key();
                    let specs = vec![(date_label, opts.target_date)];
                    let rep = pack_google_gpkg(
                        &runtime.engine,
                        &aoi,
                        req.zoom,
                        &specs,
                        opts.match_policy,
                        opts.max_date_diff_days,
                        opts.fallback_levels,
                        if opts.force_no_limit {
                            None
                        } else {
                            opts.max_tiles
                        },
                        &req.out_path,
                        opts.overwrite,
                    )
                    .await?;
                    serde_json::to_value(rep)
                        .map_err(|e| GehiError::io(format!("Serialize report failed: {e}")))
                }
                "mbtiles" => {
                    let resolve_opts = ResolveOptions {
                        target_date: opts.target_date,
                        match_policy: opts.match_policy,
                        max_date_diff_days: opts.max_date_diff_days,
                        fallback_levels: opts.fallback_levels,
                        max_tiles: if opts.force_no_limit {
                            None
                        } else {
                            opts.max_tiles
                        },
                    };
                    let rep = pack_google_mbtiles(
                        Arc::clone(&runtime.engine),
                        &aoi,
                        req.zoom,
                        &resolve_opts,
                        "gehi_layer",
                        &req.out_path,
                        opts.overwrite,
                    )
                    .await?;
                    serde_json::to_value(rep)
                        .map_err(|e| GehiError::io(format!("Serialize report failed: {e}")))
                }
                _ => {
                    let rep = runtime
                        .engine
                        .download_geotiff(
                            &aoi,
                            req.zoom,
                            &req.out_path,
                            &opts,
                            Some(cancel),
                            Some(progress_cb),
                        )
                        .await?;
                    let cog_report = if want_overviews || want_cog {
                        let out_p = req.out_path.clone();
                        let cog_opts = CogOptions {
                            compression,
                            overwrite: true,
                            force_pure_rust: want_overviews && !want_cog,
                            ..CogOptions::default()
                        };
                        Some(
                            tokio::task::spawn_blocking(move || {
                                build_cog_or_overviews(&out_p, &out_p, &cog_opts)
                            })
                            .await
                            .map_err(|e| GehiError::io(format!("COG task join error: {e}")))??,
                        )
                    } else {
                        None
                    };

                    let stac_path = if want_stac {
                        let stac_dest = rep.out_path.with_extension("stac.json");
                        let item_id = rep
                            .out_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("gehi_item");
                        let item_in = StacItemInput::from_download_report(item_id, &rep, want_cog);
                        let stac_rep = write_stac_item(&item_in, &stac_dest, overwrite)?;
                        Some(stac_rep.path)
                    } else {
                        None
                    };

                    let mut val = serde_json::to_value(rep)
                        .map_err(|e| GehiError::io(format!("Serialize report failed: {e}")))?;
                    if let Some(obj) = val.as_object_mut() {
                        if let Some(cr) = cog_report {
                            obj.insert(
                                "cog".to_owned(),
                                serde_json::to_value(cr).map_err(|e| {
                                    GehiError::io(format!("Serialize COG report failed: {e}"))
                                })?,
                            );
                        }
                        if let Some(sp) = stac_path {
                            obj.insert("stac_path".to_owned(), serde_json::json!(sp));
                        }
                    }
                    Ok(val)
                }
            }
        })
        .await;

        match outcome {
            Ok(val) => job.finish_ok(val),
            Err(err) => job.finish_err(&err),
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "job_id": job_id,
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct InlineFeatureInput {
    pub id: String,
    #[serde(default)]
    pub properties: serde_json::Value,
    pub geometry: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct CatalogJobRequest {
    pub features: Option<Vec<InlineFeatureInput>>,
    pub aoi_path: Option<PathBuf>,
    pub id_field: Option<String>,
    pub zoom: u8,
    pub source: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub min_coverage: Option<f64>,
    pub provider_include: Option<Vec<String>>,
    pub provider_exclude: Option<Vec<String>>,
    pub fallback_levels: Option<u8>,
    pub max_tiles: Option<usize>,
    pub force_no_limit: Option<bool>,
}

/// `POST /api/jobs/catalog` — runs joint multi-feature catalog scan (accepts inline GeoJSON features
/// straight from QGIS vector layers or an on-disk vector path).
pub async fn post_catalog_job(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CatalogJobRequest>,
) -> std::result::Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);

    let feature_specs: Vec<FeatureSpec> = if let Some(inline) = req.features {
        let mut out = Vec::with_capacity(inline.len());
        for f in inline {
            let geom_str = serde_json::to_string(&f.geometry)
                .map_err(|e| GehiError::invalid_input(format!("Invalid feature geometry: {e}")))?;
            let aoi = Aoi::from_geojson_str(&geom_str)?;
            let props = f
                .properties
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            out.push(FeatureSpec {
                id: f.id,
                aoi,
                properties: props,
            });
        }
        out
    } else if let Some(path) = req.aoi_path {
        read_features(&path, req.id_field.as_deref())?
            .into_iter()
            .map(|vf| FeatureSpec {
                id: vf.id,
                aoi: vf.aoi,
                properties: vf.properties,
            })
            .collect()
    } else {
        return Err(ApiError(GehiError::invalid_input(
            "Provide either `features` (inline GeoJSON) or `aoi_path`",
        )));
    };

    let source = ImagerySource::parse_str(req.source.as_deref().unwrap_or("google"))?;

    let date_from = req
        .date_from
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PackedDate::parse_iso)
        .transpose()?;
    let date_to = req
        .date_to
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(PackedDate::parse_iso)
        .transpose()?;

    let opts = CatalogOptions {
        zoom: req.zoom,
        date_from,
        date_to,
        min_coverage: req.min_coverage.unwrap_or(0.0),
        provider_include: req.provider_include,
        provider_exclude: req.provider_exclude,
        source,
        fallback_levels: req.fallback_levels.unwrap_or(0).min(8),
        max_tiles: req.max_tiles,
        force_no_limit: req.force_no_limit.unwrap_or(false),
    };

    let job = state.jobs.create("catalog");
    let job_id = job.id.clone();
    let runtime = state.runtime();

    tokio::spawn(async move {
        job.emit_progress(ProgressEvent {
            phase: ProgressPhase::ResolvingPackets,
            completed: 0,
            total: feature_specs.len(),
            failed: 0,
            cached: 0,
            bytes_downloaded: 0,
            message: format!(
                "Scanning {} feature(s) at z{}",
                feature_specs.len(),
                opts.zoom
            ),
        });

        let res = run_cancellable(&job, async {
            runtime
                .engine
                .query_catalog(&feature_specs, &opts)
                .await
                .and_then(|rep| {
                    serde_json::to_value(rep)
                        .map_err(|e| GehiError::io(format!("Serialize catalog report failed: {e}")))
                })
        })
        .await;
        match res {
            Ok(val) => job.finish_ok(val),
            Err(err) => job.finish_err(&err),
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "job_id": job_id,
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct BatchTaskItemRequest {
    pub id: String,
    #[serde(flatten)]
    pub aoi: AoiInputSpec,
    pub zoom: u8,
    pub out_path: PathBuf,
    pub source: Option<String>,
    pub date: Option<String>,
    pub match_policy: Option<String>,
    pub fallback_levels: Option<u8>,
    pub compression: Option<String>,
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct BatchJobRequest {
    pub tasks: Vec<BatchTaskItemRequest>,
    pub job_dir: Option<PathBuf>,
    pub max_active_tasks: Option<usize>,
    pub max_ram_mb: Option<u64>,
    pub retry_only_retryable: Option<bool>,
}

struct WaybackBatchItem {
    id: String,
    aoi: Aoi,
    zoom: u8,
    out_path: PathBuf,
    date_spec: ParsedDateSpec,
    match_policy: gehi_core::DateMatchPolicy,
    compression: Compression,
    jpeg_passthrough: bool,
    overwrite: bool,
}

/// `POST /api/jobs/batch` — launches a concurrent multi-task download batch with SSE progress.
pub async fn post_batch_job(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<BatchJobRequest>,
) -> std::result::Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    state.metrics.api_requests.fetch_add(1, Ordering::Relaxed);
    let total_tasks = req.tasks.len();
    let mut google_indices: Vec<usize> = Vec::new();
    let mut google_tasks: Vec<BatchDownloadTask> = Vec::new();
    let mut wayback_indices: Vec<usize> = Vec::new();
    let mut wayback_tasks: Vec<WaybackBatchItem> = Vec::new();

    for (idx, item) in req.tasks.into_iter().enumerate() {
        let aoi = item.aoi.into_aoi()?;
        let date_spec = ParsedDateSpec::parse_str(item.date.as_deref().unwrap_or("latest"))?;
        let match_policy = parse_policy_opt(item.match_policy.as_deref())?;
        let (compression, jpeg_passthrough) = parse_compression(item.compression.as_deref(), 85)?;
        let source = parse_single_source(item.source.as_deref(), "/api/jobs/batch")?;
        if source == ImagerySource::EsriWayback {
            wayback_indices.push(idx);
            wayback_tasks.push(WaybackBatchItem {
                id: item.id,
                aoi,
                zoom: item.zoom,
                out_path: item.out_path,
                date_spec,
                match_policy,
                compression,
                jpeg_passthrough,
                overwrite: item.overwrite.unwrap_or(false),
            });
        } else {
            let opts = DownloadOptions {
                target_date: date_spec.as_date(),
                match_policy,
                fallback_levels: item.fallback_levels.unwrap_or(0).min(8),
                compression,
                jpeg_passthrough,
                overwrite: item.overwrite.unwrap_or(false),
                ..DownloadOptions::default()
            };
            google_indices.push(idx);
            google_tasks.push(BatchDownloadTask {
                id: item.id,
                source,
                aoi,
                zoom: item.zoom,
                out_path: item.out_path,
                options: opts,
            });
        }
    }

    let batch_opts = BatchOptions {
        max_active_tasks: req.max_active_tasks.unwrap_or(16).clamp(1, 32),
        max_ram_bytes: req.max_ram_mb.unwrap_or(512).saturating_mul(1024 * 1024),
        job_dir: req.job_dir,
        retry_only_retryable: req.retry_only_retryable.unwrap_or(false),
    };

    let job = state.jobs.create("batch");
    let job_id = job.id.clone();
    let runtime = state.runtime();

    tokio::spawn(async move {
        let cancel = Arc::clone(&job.cancel);
        let job_cb = Arc::clone(&job);
        let progress_cb: ProgressCallback = Arc::new(move |ev: ProgressEvent| {
            job_cb.emit_progress(ev);
        });
        let res = run_cancellable(&job, async {
            let mut ordered: Vec<Option<serde_json::Value>> = vec![None; total_tasks];

            if !google_tasks.is_empty() {
                let g_results = runtime
                    .engine
                    .download_batch_with_options(
                        google_tasks,
                        &batch_opts,
                        Some(Arc::clone(&cancel)),
                        Some(progress_cb),
                    )
                    .await?;
                for (orig_idx, item) in google_indices.into_iter().zip(g_results) {
                    ordered[orig_idx] = Some(serde_json::to_value(item).map_err(|e| {
                        GehiError::io(format!("Serialize batch result failed: {e}"))
                    })?);
                }
            }

            for (orig_idx, item) in wayback_indices.into_iter().zip(wayback_tasks) {
                if cancel.load(Ordering::SeqCst) {
                    return Err(GehiError::cancelled("Job cancelled by client"));
                }
                let wz = item.zoom.min(WAYBACK_MAX_ZOOM);
                let wb_outcome = async {
                    let release = runtime
                        .wayback
                        .resolve_release_spec(
                            item.date_spec.as_release_num(),
                            item.date_spec.as_date(),
                            item.match_policy,
                            None,
                        )
                        .await?;
                    let wb_opts = WaybackDownloadOptions {
                        compression: item.compression,
                        jpeg_passthrough: item.jpeg_passthrough,
                        overwrite: item.overwrite,
                        ..WaybackDownloadOptions::default()
                    };
                    runtime
                        .wayback
                        .download_geotiff_with_options(
                            &item.aoi,
                            wz,
                            &release,
                            &item.out_path,
                            &wb_opts,
                        )
                        .await
                }
                .await;
                let entry = match wb_outcome {
                    Ok(report) => serde_json::json!({
                        "id": item.id,
                        "out_path": item.out_path,
                        "report": report,
                    }),
                    Err(err) => serde_json::json!({
                        "id": item.id,
                        "out_path": item.out_path,
                        "error": err,
                    }),
                };
                ordered[orig_idx] = Some(entry);
            }

            let final_list: Vec<serde_json::Value> = ordered.into_iter().flatten().collect();
            Ok(serde_json::Value::Array(final_list))
        })
        .await;
        match res {
            Ok(val) => job.finish_ok(val),
            Err(err) => job.finish_err(&err),
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "ok": true,
            "job_id": job_id,
        })),
    ))
}

/// `GET /api/jobs`
pub async fn list_jobs(State(state): State<Arc<ServerState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "jobs": state.jobs.list(),
    }))
}

/// `GET /api/jobs/{id}`
pub async fn get_job(
    State(state): State<Arc<ServerState>>,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let job = state
        .jobs
        .get(&id)
        .ok_or_else(|| GehiError::no_data(format!("Job '{id}' not found")))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "job": job.snapshot(),
    })))
}

/// `DELETE /api/jobs/{id}`
pub async fn cancel_job(
    State(state): State<Arc<ServerState>>,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Json<serde_json::Value>, ApiError> {
    let job = state
        .jobs
        .get(&id)
        .ok_or_else(|| GehiError::no_data(format!("Job '{id}' not found")))?;
    job.request_cancel();
    Ok(Json(serde_json::json!({
        "ok": true,
        "job_id": id,
        "cancelling": true,
    })))
}

fn terminal_event_from_snapshot(snap: &JobSnapshot) -> Option<JobSseEvent> {
    match snap.status {
        JobStatus::Completed => Some(JobSseEvent::Completed {
            result: snap.result.clone().unwrap_or(serde_json::Value::Null),
        }),
        JobStatus::Failed => Some(JobSseEvent::Failed {
            error: snap
                .error
                .clone()
                .unwrap_or_else(|| "Job failed".to_owned()),
            code: "GEHI_JOB_FAILED".to_owned(),
        }),
        JobStatus::Cancelled => Some(JobSseEvent::Cancelled {
            message: snap
                .error
                .clone()
                .unwrap_or_else(|| "Job cancelled".to_owned()),
        }),
        JobStatus::Running => None,
    }
}

fn is_terminal_event(ev: &JobSseEvent) -> bool {
    matches!(
        ev,
        JobSseEvent::Completed { .. } | JobSseEvent::Failed { .. } | JobSseEvent::Cancelled { .. }
    )
}

/// Builds a resilient event stream for a job that recovers from `broadcast::RecvError::Lagged`
/// by re-reading `job.snapshot()`, guaranteeing slow SSE consumers never miss terminal events.
pub(crate) fn job_event_stream(
    job: Arc<JobRecord>,
    rx: broadcast::Receiver<JobSseEvent>,
) -> impl Stream<Item = JobSseEvent> + Send + 'static {
    let snap = job.snapshot();
    let (pending, done) = match terminal_event_from_snapshot(&snap) {
        Some(term) => (Some(term), true),
        None => (
            snap.last_progress
                .map(|p| JobSseEvent::Progress { progress: p }),
            false,
        ),
    };

    struct State {
        job: Arc<JobRecord>,
        rx: broadcast::Receiver<JobSseEvent>,
        pending: Option<JobSseEvent>,
        done: bool,
    }

    let init = State {
        job,
        rx,
        pending,
        done,
    };

    stream::unfold(init, |mut st| async move {
        if let Some(ev) = st.pending.take() {
            if is_terminal_event(&ev) {
                st.done = true;
            }
            return Some((ev, st));
        }
        if st.done {
            return None;
        }
        loop {
            match st.rx.recv().await {
                Ok(ev) => {
                    if is_terminal_event(&ev) {
                        st.done = true;
                    }
                    return Some((ev, st));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let snap = st.job.snapshot();
                    if let Some(term) = terminal_event_from_snapshot(&snap) {
                        st.done = true;
                        return Some((term, st));
                    }
                    if let Some(progress) = snap.last_progress {
                        return Some((JobSseEvent::Progress { progress }, st));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    st.done = true;
                    let snap = st.job.snapshot();
                    return terminal_event_from_snapshot(&snap).map(|term| (term, st));
                }
            }
        }
    })
}

/// `GET /api/jobs/{id}/events` — Server-Sent Events stream of live job progress & terminal status.
pub async fn stream_job_events(
    State(state): State<Arc<ServerState>>,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Sse<impl Stream<Item = std::result::Result<Event, Infallible>>>, ApiError>
{
    let job = state
        .jobs
        .get(&id)
        .ok_or_else(|| GehiError::no_data(format!("Job '{id}' not found")))?;

    let rx = job.tx.subscribe();
    let event_stream = futures_util::StreamExt::map(job_event_stream(job, rx), |ev| {
        let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_owned());
        Ok::<Event, Infallible>(Event::default().data(data))
    });

    Ok(Sse::new(event_stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(10))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::JobManager;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn sse_stream_recovers_terminal_event_after_broadcast_lag() {
        let mgr = JobManager::default();
        let job = mgr.create("download");
        let rx = job.tx.subscribe();

        // Overflow the broadcast ring buffer (capacity 256) before the consumer polls,
        // then finish the job so both progress and terminal events are lagged past.
        for i in 0..400usize {
            job.emit_progress(ProgressEvent {
                phase: ProgressPhase::ResolvingPackets,
                completed: i,
                total: 400,
                failed: 0,
                cached: 0,
                bytes_downloaded: 0,
                message: format!("tile {i}"),
            });
        }
        job.finish_ok(serde_json::json!({"ok": true, "tiles": 400}));

        // Even though the receiver lagged past every event including Completed,
        // job_event_stream MUST recover Completed from job.snapshot() and terminate cleanly.
        let events: Vec<JobSseEvent> = job_event_stream(Arc::clone(&job), rx).collect().await;
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                JobSseEvent::Completed { result } if result["tiles"] == 400
            )),
            "expected recovered Completed terminal event, got: {events:?}"
        );
    }

    #[tokio::test]
    async fn run_cancellable_cancels_pending_future_immediately() {
        let mgr = JobManager::default();
        let job = mgr.create("catalog");
        let job_c = Arc::clone(&job);

        let handle = tokio::spawn(async move {
            run_cancellable(&job_c, async { std::future::pending::<Result<()>>().await }).await
        });

        tokio::task::yield_now().await;
        job.request_cancel();

        let err = handle.await.unwrap().unwrap_err();
        assert_eq!(err.code, gehi_core::ErrorCode::Cancelled);
    }
}
