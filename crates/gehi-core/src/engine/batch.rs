//! Global Flattened Batch Scheduler, Job Ledger (`job_state.jsonl` + `failed_tasks.*`),
//! and One-Click Resume (`engine/batch.rs`).
//!
//! Saturates single & multi-proxy HTTP/2 bandwidth even for 100+ tiny polygons × multi-date:
//! - **Phase 1**: Joint BFS `qp-*` packet pass across ALL runnable tasks in the batch.
//! - **Phase 2**: Keeps up to `max_active_tasks` (RAM-bounded `<= 512 MiB`) active simultaneously,
//!   feeding ALL unique tile URLs across active tasks into ONE global concurrent fetch + decode
//!   stream with `Arc<RgbTile>` fan-out so shared URLs are fetched & decoded strictly ONCE.

use crate::bfs::fetch_packets_bfs;
use crate::engine::GehiEngine;
use crate::engine::config::{DateMatchPolicy, ResolveOptions};
use crate::engine::download::{check_download_outputs_overwrite, emit_progress, write_json_atomic};
use crate::engine::preview::PreviewAccumulator;
use crate::engine::resolve::{
    check_cancelled, fetch_candidate_chain, is_cancelled, source_fetch_key,
    validate_fallback_levels,
};
use crate::engine::types::{
    BatchDownloadTask, BatchTaskResult, DownloadReport, FetchedSourcePayload, JobTelemetry,
    ProgressCallback, ProgressPhase, ProvenanceReport, TilePlan,
};
use crate::error::{ErrorCode, GehiError, Result};
use crate::export::{
    GpkgRasterWriter, GpkgTileCrs, GpkgWriteReport, MbtilesOptions, MbtilesWriteReport,
    MbtilesWriter, keyhole_row_to_gpkg_row,
};
use crate::proto::DatedTileRecord;
use crate::provider::{WAYBACK_MAX_ZOOM, WaybackTile, aoi_to_xyz_tiles};
use crate::raster::{
    DEFAULT_MAX_RASTER_BYTES, GeoTiffWriterOptions, RasterGridSpec, RgbTile,
    StreamingGeoTiffWriter, TILE_SIZE, crop_and_upscale_parent, encode_rgba_png,
    inspect_geotiff_metadata, render_xyz_rgba, reproject_with_gdalwarp,
    write_preview_png_with_overwrite, write_world_file_from_geotransform, xyz_tile_bounds,
};
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use tempfile::NamedTempFile;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const DECODED_TILE_BYTES: u64 = (TILE_SIZE * TILE_SIZE * 3) as u64;
const MAX_CONCURRENT_WRITERS: usize = 8;

type GpkgStreamingLayerPayload = (String, u8, Vec<(u32, u32, Arc<Vec<u8>>)>);
type MbtilesStreamingXyzPayload = (WaybackTile, Vec<(KeyholeTile, Arc<RgbTile>)>);

/// One dated imagery layer to pack losslessly into a multi-temporal GeoPackage group.
#[derive(Debug, Clone)]
pub struct BatchGpkgLayerSpec {
    pub layer_name: String,
    pub aoi: Aoi,
    pub zoom: u8,
    pub resolve_opts: ResolveOptions,
    pub force_no_limit: bool,
}

/// One output GeoPackage file (`out_path`) containing 1..N temporal layers.
#[derive(Debug, Clone)]
pub struct BatchGpkgGroup {
    pub id: String,
    pub out_path: PathBuf,
    pub overwrite: bool,
    pub layers: Vec<BatchGpkgLayerSpec>,
}

/// Per-group outcome returned by [`GehiEngine::download_batch_gpkg`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchGpkgTaskResult {
    pub id: String,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<GpkgWriteReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<GehiError>,
}

/// Per-task outcome returned by [`GehiEngine::download_batch_mbtiles`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchMbtilesTaskResult {
    pub id: String,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<MbtilesWriteReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<GehiError>,
}

/// Configuration for [`GehiEngine::download_batch_with_options`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchOptions {
    /// Maximum number of tasks active simultaneously in each flattened fetch wave (`1..=32`, default `16`).
    pub max_active_tasks: usize,
    /// Maximum decoded tile RAM budget per active wave (default `512 MiB`).
    pub max_ram_bytes: u64,
    /// Optional directory where `job_state.jsonl`, `failed_tasks.jsonl`, and `failed_tasks.csv` are persisted.
    pub job_dir: Option<PathBuf>,
    /// When resuming from `job_dir`, only retry failed tasks whose `retryable == true`.
    pub retry_only_retryable: bool,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            max_active_tasks: 16,
            max_ram_bytes: DEFAULT_MAX_RASTER_BYTES,
            job_dir: None,
            retry_only_retryable: false,
        }
    }
}

/// Lifecycle state of a task in [`JobLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLedgerStatus {
    Pending,
    Done,
    Failed,
    Skipped,
}

/// Persistent ledger record for one batch task in `job_state.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLedgerEntry {
    pub task_id: String,
    pub status: TaskLedgerStatus,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceReport>,
    pub updated_at_utc: String,
}

/// Persistent job ledger stored in `job_dir/job_state.jsonl`, with failure exports
/// `failed_tasks.jsonl` and `failed_tasks.csv`.
#[derive(Debug, Clone)]
pub struct JobLedger {
    job_dir: PathBuf,
    entries: BTreeMap<String, JobLedgerEntry>,
}

impl JobLedger {
    /// Opens or initializes a [`JobLedger`] in `job_dir`, replaying any existing `job_state.jsonl`.
    pub fn open(job_dir: impl AsRef<Path>) -> Result<Self> {
        let job_dir = job_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&job_dir)?;

        let mut entries = BTreeMap::new();
        let state_path = job_dir.join("job_state.jsonl");
        if state_path.is_file() {
            let file = std::fs::File::open(&state_path)?;
            let reader = std::io::BufReader::new(file);
            for line in reader.lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<JobLedgerEntry>(trimmed) {
                    entries.insert(entry.task_id.clone(), entry);
                }
            }
        }

        Ok(Self { job_dir, entries })
    }

    pub fn job_dir(&self) -> &Path {
        &self.job_dir
    }

    pub fn get(&self, task_id: &str) -> Option<&JobLedgerEntry> {
        self.entries.get(task_id)
    }

    pub fn entries(&self) -> &BTreeMap<String, JobLedgerEntry> {
        &self.entries
    }

    /// Appends `entry` to `job_state.jsonl` and updates the in-memory ledger state.
    pub fn record(&mut self, entry: JobLedgerEntry) -> Result<()> {
        let state_path = self.job_dir.join("job_state.jsonl");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state_path)?;
        let line = serde_json::to_string(&entry)
            .map_err(|e| GehiError::io(format!("Failed to serialize ledger entry: {e}")))?;
        writeln!(file, "{line}")?;
        file.flush()?;
        self.entries.insert(entry.task_id.clone(), entry);
        Ok(())
    }

    /// Persists `failed_tasks.jsonl` and `failed_tasks.csv` summarizing all currently failed tasks.
    pub fn write_failure_reports(&self) -> Result<(PathBuf, PathBuf)> {
        let failed: Vec<&JobLedgerEntry> = self
            .entries
            .values()
            .filter(|e| e.status == TaskLedgerStatus::Failed)
            .collect();

        // 1. failed_tasks.jsonl
        let jsonl_path = self.job_dir.join("failed_tasks.jsonl");
        {
            let mut tmp = NamedTempFile::new_in(&self.job_dir)?;
            for entry in &failed {
                let line = serde_json::to_string(entry).map_err(|e| {
                    GehiError::io(format!("Failed to serialize failed_tasks.jsonl entry: {e}"))
                })?;
                writeln!(tmp, "{line}")?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(&jsonl_path).map_err(|e| {
                GehiError::io(format!(
                    "Failed to persist '{}': {}",
                    jsonl_path.display(),
                    e.error
                ))
            })?;
        }

        // 2. failed_tasks.csv
        let csv_path = self.job_dir.join("failed_tasks.csv");
        {
            let tmp = NamedTempFile::new_in(&self.job_dir)?;
            {
                let mut wtr = csv::Writer::from_writer(tmp.as_file());
                wtr.write_record([
                    "task_id",
                    "out_path",
                    "error_code",
                    "retryable",
                    "error_message",
                    "updated_at_utc",
                ])
                .map_err(|e| {
                    GehiError::io(format!("Failed to write failed_tasks.csv header: {e}"))
                })?;
                for entry in &failed {
                    let code_str = entry
                        .error_code
                        .map(|c| format!("{c:?}"))
                        .unwrap_or_default();
                    wtr.write_record([
                        entry.task_id.as_str(),
                        &entry.out_path.to_string_lossy(),
                        code_str.as_str(),
                        if entry.retryable { "true" } else { "false" },
                        entry.error_message.as_deref().unwrap_or(""),
                        entry.updated_at_utc.as_str(),
                    ])
                    .map_err(|e| {
                        GehiError::io(format!("Failed to write failed_tasks.csv row: {e}"))
                    })?;
                }
                wtr.flush()
                    .map_err(|e| GehiError::io(format!("Failed to flush failed_tasks.csv: {e}")))?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(&csv_path).map_err(|e| {
                GehiError::io(format!(
                    "Failed to persist '{}': {}",
                    csv_path.display(),
                    e.error
                ))
            })?;
        }

        Ok((jsonl_path, csv_path))
    }
}

impl GehiEngine {
    /// Executes a batch of GeoTIFF download tasks using the **Global Flattened Batch Scheduler**:
    /// - Phase 1: Joint BFS `qp-*` packet pass across all tasks.
    /// - Phase 2: Flattened concurrent tile fetch + decode stream across active tasks with
    ///   `Arc<RgbTile>` fan-out so shared URLs are fetched & decoded strictly once.
    pub async fn download_batch(
        &self,
        tasks: Vec<BatchDownloadTask>,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchTaskResult>> {
        self.download_batch_with_options(tasks, &BatchOptions::default(), cancel, progress)
            .await
    }

    /// One-click resume for a batch job persisted in `job_dir`:
    /// - Skips tasks marked `done` whose output file exists and is non-empty.
    /// - When `retry_only_retryable == true`, also skips `failed` tasks with `retryable == false`.
    /// - Re-runs all remaining `pending`/`failed` tasks through the Global Flattened Batch Scheduler.
    pub async fn resume_batch(
        &self,
        job_dir: &Path,
        tasks: Vec<BatchDownloadTask>,
        retry_only_retryable: bool,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchTaskResult>> {
        let opts = BatchOptions {
            job_dir: Some(job_dir.to_path_buf()),
            retry_only_retryable,
            ..BatchOptions::default()
        };
        self.download_batch_with_options(tasks, &opts, cancel, progress)
            .await
    }

    /// Executes a batch of GeoTIFF download tasks with explicit [`BatchOptions`] (wave concurrency,
    /// RAM budget, and optional persistent [`JobLedger`] in `job_dir`).
    pub async fn download_batch_with_options(
        &self,
        tasks: Vec<BatchDownloadTask>,
        batch_opts: &BatchOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchTaskResult>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        check_cancelled(cancel.as_ref())?;

        // Check duplicate output paths up front before doing any network work.
        validate_no_duplicate_batch_outputs(&tasks)?;

        let mut ledger = match batch_opts.job_dir.as_ref() {
            Some(dir) => Some(JobLedger::open(dir)?),
            None => None,
        };

        let task_count = tasks.len();
        let mut results: Vec<Option<BatchTaskResult>> = vec![None; task_count];
        let mut runnable_indices: Vec<usize> = Vec::with_capacity(task_count);

        // Resume filtering + upfront per-task validation (budget, fallback, overwrite).
        struct PreparedTask {
            task_idx: usize,
            grid: RasterGridSpec,
            plans: Vec<TilePlan>,
            unique_sids: Vec<usize>,
            plan_sids: Vec<Option<usize>>,
            started: Instant,
        }

        let mut pre_validated: Vec<(usize, Vec<KeyholeTile>, RasterGridSpec)> = Vec::new();

        for (idx, task) in tasks.iter().enumerate() {
            // Check ledger resume state.
            if let Some(ref led) = ledger
                && let Some(prev) = led.get(&task.id)
            {
                if prev.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
                {
                    results[idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: None,
                    });
                    continue;
                }
                if batch_opts.retry_only_retryable
                    && prev.status == TaskLedgerStatus::Failed
                    && !prev.retryable
                {
                    results[idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(GehiError::invalid_input(
                            prev.error_message
                                .clone()
                                .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                        )),
                    });
                    continue;
                }
            }

            if let Some(ref mut led) = ledger {
                led.record(JobLedgerEntry {
                    task_id: task.id.clone(),
                    status: TaskLedgerStatus::Pending,
                    out_path: task.out_path.clone(),
                    error_code: None,
                    error_message: None,
                    retryable: true,
                    provenance: None,
                    updated_at_utc: Utc::now().to_rfc3339(),
                })?;
            }

            let validation = (|| -> Result<(Vec<KeyholeTile>, RasterGridSpec)> {
                validate_fallback_levels(task.options.fallback_levels)?;
                check_download_outputs_overwrite(&task.out_path, &task.options)?;
                let tiles = self.enumerate_tiles_with_budget(
                    &task.aoi,
                    task.zoom,
                    task.options.max_tiles,
                    task.options.force_no_limit,
                )?;
                let grid = RasterGridSpec::from_bbox(&task.aoi.bounds(), task.zoom)?;
                Ok((tiles, grid))
            })();

            match validation {
                Ok((tiles, grid)) => {
                    runnable_indices.push(idx);
                    pre_validated.push((idx, tiles, grid));
                }
                Err(err) => {
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: task.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(err),
                    });
                }
            }
        }

        if pre_validated.is_empty() {
            if let Some(ref led) = ledger {
                let _ = led.write_failure_reports();
            }
            self.cache.flush().await?;
            return Ok(results
                .into_iter()
                .map(|r| r.expect("every task populated"))
                .collect());
        }

        // Phase 1: ONE Joint BFS `qp-*` packet pass across ALL runnable tasks simultaneously!
        emit_progress(
            progress.as_ref(),
            ProgressPhase::DbRoot,
            0,
            pre_validated.len(),
            0,
            0,
            0,
            "Loading dbRoot.v5 for batch",
        );
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel.as_ref())?;

        let mut all_unique_tiles_set: HashSet<String> = HashSet::new();
        let mut all_unique_tiles: Vec<KeyholeTile> = Vec::new();
        let mut max_fallback: u8 = 0;

        for (task_idx, tiles, _) in &pre_validated {
            max_fallback = max_fallback.max(tasks[*task_idx].options.fallback_levels);
            for t in tiles {
                if all_unique_tiles_set.insert(t.path.clone()) {
                    all_unique_tiles.push(t.clone());
                }
            }
        }

        emit_progress(
            progress.as_ref(),
            ProgressPhase::ResolvingPackets,
            0,
            all_unique_tiles.len(),
            0,
            0,
            0,
            format!(
                "Joint BFS packet resolution across {} batch tasks ({} unique tiles)",
                pre_validated.len(),
                all_unique_tiles.len()
            ),
        );

        let joint_tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &all_unique_tiles,
            max_fallback,
            cancel.as_ref(),
        )
        .await?;
        check_cancelled(cancel.as_ref())?;

        // Resolve each task's TilePlans from the shared joint BfsPacketTree and intern all
        // unique `(got_path, candidates)` sources into a global source table.
        let mut global_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut source_index: HashMap<String, usize> = HashMap::new();
        let mut prepared_tasks: Vec<PreparedTask> = Vec::with_capacity(pre_validated.len());

        for (task_idx, tiles, grid) in pre_validated {
            let task = &tasks[task_idx];
            let plans = self
                .resolve_tiles_from_tree(
                    &loaded.parsed,
                    &joint_tree,
                    &tiles,
                    task.options.target_date,
                    task.options.match_policy,
                    task.options.max_date_diff_days,
                    task.options.fallback_levels,
                    false,
                )
                .await?;

            let mut seen_sids: HashSet<usize> = HashSet::new();
            let mut unique_sids: Vec<usize> = Vec::new();
            let mut plan_sids: Vec<Option<usize>> = vec![None; plans.len()];
            for (p_idx, p) in plans.iter().enumerate() {
                if let Some(ref got) = p.got_tile
                    && !p.candidates.is_empty()
                {
                    let key = source_fetch_key(&got.path, &p.candidates);
                    let sid = if let Some(&existing) = source_index.get(&key) {
                        existing
                    } else {
                        let new_sid = global_sources.len();
                        source_index.insert(key, new_sid);
                        global_sources.push((got.path.clone(), p.candidates.clone()));
                        new_sid
                    };
                    if seen_sids.insert(sid) {
                        unique_sids.push(sid);
                    }
                    plan_sids[p_idx] = Some(sid);
                }
            }

            prepared_tasks.push(PreparedTask {
                task_idx,
                grid,
                plans,
                unique_sids,
                plan_sids,
                started: Instant::now(),
            });
        }

        // Phase 2: Continuous Sliding Window + Max-Overlap Greedy Admission!
        // Keeps up to `max_active` tasks active simultaneously within `max_ram_bytes`, feeding
        // ONE global concurrent fetch stream and dispatching each task's GeoTIFF write to a
        // bounded `spawn_blocking` writer pool the instant its last tile arrives.
        let max_active = batch_opts.max_active_tasks.clamp(1, 32);
        let max_ram = batch_opts.max_ram_bytes.max(DECODED_TILE_BYTES * 16);
        let max_active_sources = (max_ram / DECODED_TILE_BYTES).max(16) as usize;
        let max_in_flight = self.max_tile_in_flight();
        let max_queued_writers = max_active.max(MAX_CONCURRENT_WRITERS);

        enum SourcePayload {
            InFlight,
            Ready(Option<DecodedSourceTile>),
            Failed(GehiError),
        }

        struct SourceEntry {
            payload: SourcePayload,
            refcount: usize,
            dependents: Vec<usize>,
        }

        let mut pending_tasks: Vec<usize> = Vec::with_capacity(prepared_tasks.len());
        let mut huge_tasks: Vec<usize> = Vec::new();
        for (prep_idx, prep) in prepared_tasks.iter().enumerate() {
            if prep.unique_sids.len() > max_active_sources {
                huge_tasks.push(prep_idx);
            } else {
                pending_tasks.push(prep_idx);
            }
        }

        let mut active_tasks: HashMap<usize, usize> = HashMap::with_capacity(max_active);
        let mut source_states: HashMap<usize, SourceEntry> = HashMap::new();
        let mut fetch_queue: VecDeque<usize> = VecDeque::new();
        let mut fetch_join_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> =
            JoinSet::new();
        let mut writer_join_set: JoinSet<(usize, Result<DownloadReport>)> = JoinSet::new();
        let writer_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WRITERS));
        let batch_telemetry = Arc::new(JobTelemetry::default());

        let mut completed_tasks = 0usize;
        let mut failed_tasks = 0usize;
        let total_runnable = prepared_tasks.len();

        let dispatch_ready_geotiff =
            |prep_idx: usize,
             source_states: &mut HashMap<usize, SourceEntry>,
             writer_join_set: &mut JoinSet<(usize, Result<DownloadReport>)>| {
                let prep = &prepared_tasks[prep_idx];
                let task_idx = prep.task_idx;

                let mut fetch_err: Option<GehiError> = None;
                for &sid in &prep.unique_sids {
                    if let Some(entry) = source_states.get(&sid)
                        && let SourcePayload::Failed(ref err) = entry.payload
                    {
                        fetch_err = Some(err.clone());
                        break;
                    }
                }

                let task_tiles: HashMap<usize, Option<DecodedSourceTile>> = if fetch_err.is_none() {
                    let mut map = HashMap::with_capacity(prep.unique_sids.len());
                    for &sid in &prep.unique_sids {
                        if let Some(entry) = source_states.get(&sid)
                            && let SourcePayload::Ready(ref tile_opt) = entry.payload
                        {
                            map.insert(sid, tile_opt.clone());
                        }
                    }
                    map
                } else {
                    HashMap::new()
                };

                // Decrement refcounts and evict decoded tiles immediately when refcount hits 0.
                for &sid in &prep.unique_sids {
                    let evict = if let Some(entry) = source_states.get_mut(&sid) {
                        entry.refcount = entry.refcount.saturating_sub(1);
                        entry.refcount == 0
                    } else {
                        false
                    };
                    if evict {
                        source_states.remove(&sid);
                    }
                }

                if let Some(err) = fetch_err {
                    writer_join_set.spawn(async move { (task_idx, Err(err)) });
                    return;
                }

                let task = tasks[task_idx].clone();
                let grid = prep.grid;
                let plans = prep.plans.clone();
                let plan_sids = prep.plan_sids.clone();
                let dbroot_parsed = Arc::clone(&loaded.parsed);
                let gdalwarp_bin = self.config.gdalwarp_bin.clone();
                let max_raster_bytes =
                    self.effective_max_raster_bytes(task.options.max_raster_bytes);
                let started = prep.started;
                let sem = Arc::clone(&writer_sem);

                writer_join_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.expect("writer semaphore closed");
                    let res = tokio::task::spawn_blocking(move || {
                        finalize_streaming_task_geotiff(
                            &task,
                            grid,
                            &plans,
                            &plan_sids,
                            &task_tiles,
                            &dbroot_parsed,
                            gdalwarp_bin.as_deref(),
                            max_raster_bytes,
                            started,
                        )
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(GehiError::io(format!(
                            "Batch GeoTIFF finalize task panicked: {e}"
                        )))
                    });
                    (task_idx, res)
                });
            };

        let spawn_fetch = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                           sid: usize| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = Arc::clone(&batch_telemetry);
            let decode_sem = Arc::clone(&self.decode_sem);
            let base_override = self.config.base_url_override.clone();
            let ks = Arc::clone(&loaded.parsed.keystream);
            let (path, candidates) = global_sources[sid].clone();
            js.spawn(async move {
                let res = fetch_candidate_chain(
                    &egress,
                    &cache,
                    &telemetry,
                    Some(&job_tel),
                    &decode_sem,
                    base_override.as_deref(),
                    &path,
                    &candidates,
                    &ks,
                    true,
                )
                .await;
                (sid, res)
            });
        };

        let admit_next_tasks =
            |pending_tasks: &mut Vec<usize>,
             active_tasks: &mut HashMap<usize, usize>,
             source_states: &mut HashMap<usize, SourceEntry>,
             fetch_queue: &mut VecDeque<usize>,
             writer_join_set: &mut JoinSet<(usize, Result<DownloadReport>)>| {
                while active_tasks.len() < max_active
                    && writer_join_set.len() < max_queued_writers
                    && !pending_tasks.is_empty()
                {
                    let mut best_pos: Option<usize> = None;
                    let mut best_score: (usize, std::cmp::Reverse<usize>) =
                        (0, std::cmp::Reverse(usize::MAX));

                    for (pos, &prep_idx) in pending_tasks.iter().enumerate() {
                        let sids = &prepared_tasks[prep_idx].unique_sids;
                        let mut overlap = 0usize;
                        let mut new_sources = 0usize;
                        for &sid in sids {
                            if source_states.contains_key(&sid) {
                                overlap += 1;
                            } else {
                                new_sources += 1;
                            }
                        }
                        if source_states.len() + new_sources > max_active_sources {
                            continue;
                        }
                        let score = (overlap, std::cmp::Reverse(new_sources));
                        if best_pos.is_none() || score > best_score {
                            best_pos = Some(pos);
                            best_score = score;
                        }
                    }

                    let Some(pos) = best_pos else {
                        break;
                    };
                    let prep_idx = pending_tasks.remove(pos);
                    let mut remaining = 0usize;

                    for &sid in &prepared_tasks[prep_idx].unique_sids {
                        if let Some(entry) = source_states.get_mut(&sid) {
                            entry.refcount += 1;
                            if matches!(entry.payload, SourcePayload::InFlight) {
                                entry.dependents.push(prep_idx);
                                remaining += 1;
                            }
                        } else {
                            source_states.insert(
                                sid,
                                SourceEntry {
                                    payload: SourcePayload::InFlight,
                                    refcount: 1,
                                    dependents: vec![prep_idx],
                                },
                            );
                            fetch_queue.push_back(sid);
                            remaining += 1;
                        }
                    }

                    if remaining == 0 {
                        dispatch_ready_geotiff(prep_idx, source_states, writer_join_set);
                    } else {
                        active_tasks.insert(prep_idx, remaining);
                    }
                }
            };

        while !active_tasks.is_empty()
            || !pending_tasks.is_empty()
            || !fetch_queue.is_empty()
            || !fetch_join_set.is_empty()
            || !writer_join_set.is_empty()
        {
            if is_cancelled(cancel.as_ref()) {
                fetch_join_set.abort_all();
                writer_join_set.abort_all();
                if let Some(ref led) = ledger {
                    let _ = led.write_failure_reports();
                }
                self.egress.persist_bbr_state(&self.cache);
                self.cache.flush().await?;
                return Err(GehiError::cancelled("Batch download cancelled"));
            }

            admit_next_tasks(
                &mut pending_tasks,
                &mut active_tasks,
                &mut source_states,
                &mut fetch_queue,
                &mut writer_join_set,
            );

            while fetch_join_set.len() < max_in_flight {
                let Some(sid) = fetch_queue.pop_front() else {
                    break;
                };
                spawn_fetch(&mut fetch_join_set, sid);
            }

            if fetch_join_set.is_empty() && writer_join_set.is_empty() {
                break;
            }

            tokio::select! {
                Some(joined) = fetch_join_set.join_next(), if !fetch_join_set.is_empty() => {
                    let (sid, outcome) = joined.map_err(|e| {
                        GehiError::network(format!("Batch GeoTIFF fetch task join failure: {e}"))
                    })?;
                    if let Err(ref err) = outcome
                        && err.code == ErrorCode::Cancelled
                    {
                        fetch_join_set.abort_all();
                        writer_join_set.abort_all();
                        if let Some(ref led) = ledger {
                            let _ = led.write_failure_reports();
                        }
                        self.egress.persist_bbr_state(&self.cache);
                        self.cache.flush().await?;
                        return Err(err.clone());
                    }

                    let payload = match outcome {
                        Ok(Some((record, _jpeg, Some(rgb), from_cache))) => {
                            SourcePayload::Ready(Some(DecodedSourceTile {
                                record,
                                rgb,
                                from_cache,
                            }))
                        }
                        Ok(_) => SourcePayload::Ready(None),
                        Err(err) => SourcePayload::Failed(err),
                    };

                    let dependents = if let Some(entry) = source_states.get_mut(&sid) {
                        entry.payload = payload;
                        std::mem::take(&mut entry.dependents)
                    } else {
                        Vec::new()
                    };

                    for prep_idx in dependents {
                        let ready = if let Some(rem) = active_tasks.get_mut(&prep_idx) {
                            *rem = rem.saturating_sub(1);
                            *rem == 0
                        } else {
                            false
                        };
                        if ready {
                            active_tasks.remove(&prep_idx);
                            dispatch_ready_geotiff(
                                prep_idx,
                                &mut source_states,
                                &mut writer_join_set,
                            );
                            admit_next_tasks(
                                &mut pending_tasks,
                                &mut active_tasks,
                                &mut source_states,
                                &mut fetch_queue,
                                &mut writer_join_set,
                            );
                            while fetch_join_set.len() < max_in_flight {
                                let Some(next_sid) = fetch_queue.pop_front() else {
                                    break;
                                };
                                spawn_fetch(&mut fetch_join_set, next_sid);
                            }
                        }
                    }
                }
                Some(joined) = writer_join_set.join_next(), if !writer_join_set.is_empty() => {
                    let (task_idx, outcome) = joined.map_err(|e| {
                        GehiError::io(format!("Batch GeoTIFF finalize task panicked: {e}"))
                    })?;
                    let task = &tasks[task_idx];
                    match outcome {
                        Ok(report) => {
                            completed_tasks += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: task.id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: task.out_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: Some(report.provenance.clone()),
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchTaskResult {
                                id: task.id.clone(),
                                out_path: task.out_path.clone(),
                                report: Some(report),
                                error: None,
                            });
                        }
                        Err(err) => {
                            failed_tasks += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: task.id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: task.out_path.clone(),
                                    error_code: Some(err.code),
                                    error_message: Some(err.message.clone()),
                                    retryable: err.retryable,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchTaskResult {
                                id: task.id.clone(),
                                out_path: task.out_path.clone(),
                                report: None,
                                error: Some(err),
                            });
                        }
                    }

                    emit_progress(
                        progress.as_ref(),
                        ProgressPhase::WritingRaster,
                        completed_tasks + failed_tasks,
                        total_runnable,
                        failed_tasks,
                        batch_telemetry.cached_tiles(),
                        batch_telemetry.bytes_downloaded(),
                        format!(
                            "Completed {}/{} batch tasks ({} failed)",
                            completed_tasks + failed_tasks,
                            total_runnable,
                            failed_tasks
                        ),
                    );
                }
            }
        }

        // Huge single-task fallback: stream O(width) directly via `download_geotiff`.
        for prep_idx in huge_tasks {
            check_cancelled(cancel.as_ref())?;
            let prep = &prepared_tasks[prep_idx];
            let task = &tasks[prep.task_idx];
            match self
                .download_geotiff(
                    &task.aoi,
                    task.zoom,
                    &task.out_path,
                    &task.options,
                    cancel.clone(),
                    progress.clone(),
                )
                .await
            {
                Ok(report) => {
                    completed_tasks += 1;
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Done,
                            out_path: task.out_path.clone(),
                            error_code: None,
                            error_message: None,
                            retryable: false,
                            provenance: Some(report.provenance.clone()),
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[prep.task_idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: Some(report),
                        error: None,
                    });
                }
                Err(err) if err.code == ErrorCode::Cancelled => {
                    if let Some(ref led) = ledger {
                        let _ = led.write_failure_reports();
                    }
                    self.egress.persist_bbr_state(&self.cache);
                    self.cache.flush().await?;
                    return Err(err);
                }
                Err(err) => {
                    failed_tasks += 1;
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: task.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[prep.task_idx] = Some(BatchTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(err),
                    });
                }
            }

            emit_progress(
                progress.as_ref(),
                ProgressPhase::WritingRaster,
                completed_tasks + failed_tasks,
                total_runnable,
                failed_tasks,
                batch_telemetry.cached_tiles(),
                batch_telemetry.bytes_downloaded(),
                format!(
                    "Completed {}/{} batch tasks ({} failed)",
                    completed_tasks + failed_tasks,
                    total_runnable,
                    failed_tasks
                ),
            );
        }

        if let Some(ref led) = ledger {
            led.write_failure_reports()?;
        }

        self.egress.persist_bbr_state(&self.cache);
        self.cache.flush().await?;

        emit_progress(
            progress.as_ref(),
            ProgressPhase::Completed,
            total_runnable,
            total_runnable,
            failed_tasks,
            0,
            0,
            format!("Batch finished: {completed_tasks} succeeded, {failed_tasks} failed"),
        );

        Ok(results
            .into_iter()
            .map(|r| r.expect("every batch task populated"))
            .collect())
    }

    /// Executes a batch of lossless GeoPackage (`.gpkg`) pack groups using the **Global Flattened
    /// Batch Scheduler** with persistent [`JobLedger`] (`job_state.jsonl`, `failed_tasks.jsonl`,
    /// `failed_tasks.csv`) and one-click resume:
    /// - Phase 1: ONE Joint BFS `qp-*` packet pass across ALL runnable groups & layers.
    /// - Phase 2: Flattened concurrent raw-JPEG fetch waves (zero JPEG decode, deduplicated URLs)
    ///   with parallel SQLite `.gpkg` finalization and per-group ledger recording.
    pub async fn download_batch_gpkg(
        &self,
        groups: Vec<BatchGpkgGroup>,
        batch_opts: &BatchOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchGpkgTaskResult>> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        check_cancelled(cancel.as_ref())?;

        // Validate no duplicate output .gpkg paths.
        {
            let mut seen: HashMap<String, &str> = HashMap::with_capacity(groups.len());
            for g in &groups {
                let key = normalize_path_key(&g.out_path);
                if let Some(prev_id) = seen.insert(key, g.id.as_str()) {
                    return Err(GehiError::invalid_input(format!(
                        "Duplicate GeoPackage output path '{}' shared by groups '{}' and '{}'",
                        g.out_path.display(),
                        prev_id,
                        g.id
                    )));
                }
            }
        }

        let mut ledger = match batch_opts.job_dir.as_ref() {
            Some(dir) => Some(JobLedger::open(dir)?),
            None => None,
        };

        let group_count = groups.len();
        let mut results: Vec<Option<BatchGpkgTaskResult>> = vec![None; group_count];

        struct PreValidatedGroup {
            group_idx: usize,
            layer_tiles: Vec<Vec<KeyholeTile>>,
        }
        struct PreparedGpkgLayer {
            layer_name: String,
            zoom: u8,
            plans: Vec<TilePlan>,
            plan_source_keys: Vec<Option<String>>,
        }
        struct PreparedGpkgGroup {
            group_idx: usize,
            layers: Vec<PreparedGpkgLayer>,
            unique_source_keys: Vec<String>,
        }

        let mut pre_validated: Vec<PreValidatedGroup> = Vec::new();

        for (idx, group) in groups.iter().enumerate() {
            if let Some(ref led) = ledger
                && let Some(prev) = led.get(&group.id)
            {
                if prev.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&group.out_path).is_ok_and(|m| m.len() > 0)
                {
                    results[idx] = Some(BatchGpkgTaskResult {
                        id: group.id.clone(),
                        out_path: group.out_path.clone(),
                        report: None,
                        error: None,
                    });
                    continue;
                }
                if batch_opts.retry_only_retryable
                    && prev.status == TaskLedgerStatus::Failed
                    && !prev.retryable
                {
                    results[idx] = Some(BatchGpkgTaskResult {
                        id: group.id.clone(),
                        out_path: group.out_path.clone(),
                        report: None,
                        error: Some(GehiError::invalid_input(
                            prev.error_message
                                .clone()
                                .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                        )),
                    });
                    continue;
                }
            }

            if let Some(ref mut led) = ledger {
                led.record(JobLedgerEntry {
                    task_id: group.id.clone(),
                    status: TaskLedgerStatus::Pending,
                    out_path: group.out_path.clone(),
                    error_code: None,
                    error_message: None,
                    retryable: true,
                    provenance: None,
                    updated_at_utc: Utc::now().to_rfc3339(),
                })?;
            }

            let validation = (|| -> Result<Vec<Vec<KeyholeTile>>> {
                if !group.overwrite && group.out_path.exists() {
                    return Err(GehiError::io(format!(
                        "Refusing to overwrite existing output file '{}'",
                        group.out_path.display()
                    )));
                }
                if group.layers.is_empty() {
                    return Err(GehiError::invalid_input(format!(
                        "GeoPackage group '{}' has zero layers",
                        group.id
                    )));
                }
                let mut all_layer_tiles = Vec::with_capacity(group.layers.len());
                for layer in &group.layers {
                    validate_fallback_levels(layer.resolve_opts.fallback_levels)?;
                    let tiles = self.enumerate_tiles_with_budget(
                        &layer.aoi,
                        layer.zoom,
                        layer.resolve_opts.max_tiles,
                        layer.force_no_limit,
                    )?;
                    all_layer_tiles.push(tiles);
                }
                Ok(all_layer_tiles)
            })();

            match validation {
                Ok(layer_tiles) => {
                    pre_validated.push(PreValidatedGroup {
                        group_idx: idx,
                        layer_tiles,
                    });
                }
                Err(err) => {
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: group.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: group.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[idx] = Some(BatchGpkgTaskResult {
                        id: group.id.clone(),
                        out_path: group.out_path.clone(),
                        report: None,
                        error: Some(err),
                    });
                }
            }
        }

        if pre_validated.is_empty() {
            if let Some(ref led) = ledger {
                let _ = led.write_failure_reports();
            }
            self.cache.flush().await?;
            return Ok(results
                .into_iter()
                .map(|r| r.expect("every gpkg group populated"))
                .collect());
        }

        // Phase 1: ONE Joint BFS `qp-*` pass across ALL runnable GPKG groups & layers!
        emit_progress(
            progress.as_ref(),
            ProgressPhase::DbRoot,
            0,
            pre_validated.len(),
            0,
            0,
            0,
            "Loading dbRoot.v5 for GPKG batch",
        );
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel.as_ref())?;

        let mut all_unique_tiles_set: HashSet<String> = HashSet::new();
        let mut all_unique_tiles: Vec<KeyholeTile> = Vec::new();
        let mut max_fallback: u8 = 0;

        for pv in &pre_validated {
            let group = &groups[pv.group_idx];
            for (layer, tiles) in group.layers.iter().zip(&pv.layer_tiles) {
                max_fallback = max_fallback.max(layer.resolve_opts.fallback_levels);
                for t in tiles {
                    if all_unique_tiles_set.insert(t.path.clone()) {
                        all_unique_tiles.push(t.clone());
                    }
                }
            }
        }

        emit_progress(
            progress.as_ref(),
            ProgressPhase::ResolvingPackets,
            0,
            all_unique_tiles.len(),
            0,
            0,
            0,
            format!(
                "Joint BFS packet resolution across {} GPKG groups ({} unique tiles)",
                pre_validated.len(),
                all_unique_tiles.len()
            ),
        );

        let joint_tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &all_unique_tiles,
            max_fallback,
            cancel.as_ref(),
        )
        .await?;
        check_cancelled(cancel.as_ref())?;

        let mut prepared_groups: Vec<PreparedGpkgGroup> = Vec::with_capacity(pre_validated.len());
        for pv in pre_validated {
            let group = &groups[pv.group_idx];
            let mut seen_keys: HashSet<String> = HashSet::new();
            let mut unique_source_keys: Vec<String> = Vec::new();
            let mut prep_layers: Vec<PreparedGpkgLayer> = Vec::with_capacity(group.layers.len());

            for (layer, tiles) in group.layers.iter().zip(pv.layer_tiles) {
                let plans = self
                    .resolve_tiles_from_tree(
                        &loaded.parsed,
                        &joint_tree,
                        &tiles,
                        layer.resolve_opts.target_date,
                        layer.resolve_opts.match_policy,
                        layer.resolve_opts.max_date_diff_days,
                        layer.resolve_opts.fallback_levels,
                        false,
                    )
                    .await?;
                let mut plan_source_keys: Vec<Option<String>> = vec![None; plans.len()];
                for (p_idx, p) in plans.iter().enumerate() {
                    if let Some(ref got) = p.got_tile
                        && !p.candidates.is_empty()
                    {
                        let key = source_fetch_key(&got.path, &p.candidates);
                        if seen_keys.insert(key.clone()) {
                            unique_source_keys.push(key.clone());
                        }
                        plan_source_keys[p_idx] = Some(key);
                    }
                }
                prep_layers.push(PreparedGpkgLayer {
                    layer_name: layer.layer_name.clone(),
                    zoom: layer.zoom,
                    plans,
                    plan_source_keys,
                });
            }

            prepared_groups.push(PreparedGpkgGroup {
                group_idx: pv.group_idx,
                layers: prep_layers,
                unique_source_keys,
            });
        }

        // Phase 2: Streaming Per-Feature Ready Flush!
        // Tiles arrive from ONE global flattened concurrent fetch stream; the instant a feature's
        // remaining tile count hits 0, its layers are extracted via zero-copy `Arc::clone`,
        // `tile_refcount` is decremented (evicting tiles as soon as refcount == 0), and its
        // `.gpkg` write is dispatched to a bounded `spawn_blocking` writer pool while HTTP
        // downloads continue at full speed for remaining features.
        let mut global_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut source_index: HashMap<String, usize> = HashMap::new();
        let mut source_consumers: Vec<Vec<usize>> = Vec::new();
        let mut tile_refcount: Vec<usize> = Vec::new();
        let mut feature_unique_sids: Vec<Vec<usize>> = Vec::with_capacity(prepared_groups.len());
        let mut remaining_tiles_by_feature: Vec<usize> = Vec::with_capacity(prepared_groups.len());

        for (prep_idx, prep) in prepared_groups.iter().enumerate() {
            let mut sids_for_feature: Vec<usize> =
                Vec::with_capacity(prep.unique_source_keys.len());
            let mut seen_sids: HashSet<usize> =
                HashSet::with_capacity(prep.unique_source_keys.len());

            for layer in &prep.layers {
                for (p_idx, plan) in layer.plans.iter().enumerate() {
                    let Some(ref key) = layer.plan_source_keys[p_idx] else {
                        continue;
                    };
                    let sid = if let Some(&existing) = source_index.get(key) {
                        existing
                    } else if let Some(ref got) = plan.got_tile {
                        let new_sid = global_sources.len();
                        source_index.insert(key.clone(), new_sid);
                        global_sources.push((got.path.clone(), plan.candidates.clone()));
                        source_consumers.push(Vec::new());
                        tile_refcount.push(0);
                        new_sid
                    } else {
                        continue;
                    };

                    if seen_sids.insert(sid) {
                        sids_for_feature.push(sid);
                        source_consumers[sid].push(prep_idx);
                        tile_refcount[sid] += 1;
                    }
                }
            }

            remaining_tiles_by_feature.push(sids_for_feature.len());
            feature_unique_sids.push(sids_for_feature);
        }

        let max_in_flight = self.max_tile_in_flight();
        let max_queued_writers = batch_opts
            .max_active_tasks
            .clamp(MAX_CONCURRENT_WRITERS, 32);
        let writer_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WRITERS));
        let wave_telemetry = Arc::new(JobTelemetry::default());

        let mut fetched_tiles: HashMap<usize, Result<Option<Arc<Vec<u8>>>>> = HashMap::new();
        let mut fetch_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> = JoinSet::new();
        let mut writer_set: JoinSet<(usize, Result<GpkgWriteReport>)> = JoinSet::new();
        let mut next_source_idx = 0usize;
        let mut completed_groups = 0usize;
        let mut failed_groups = 0usize;
        let total_runnable = prepared_groups.len();

        let dispatch_ready_gpkg =
            |prep_idx: usize,
             tile_refcount: &mut [usize],
             fetched_tiles: &mut HashMap<usize, Result<Option<Arc<Vec<u8>>>>>,
             writer_set: &mut JoinSet<(usize, Result<GpkgWriteReport>)>| {
                let prep = &prepared_groups[prep_idx];
                let group_idx = prep.group_idx;

                let mut fetch_err: Option<GehiError> = None;
                for &sid in &feature_unique_sids[prep_idx] {
                    if let Some(Err(err)) = fetched_tiles.get(&sid) {
                        fetch_err = Some(err.clone());
                        break;
                    }
                }

                let layers_payload: Vec<GpkgStreamingLayerPayload> = if fetch_err.is_none() {
                    prep.layers
                        .iter()
                        .map(|l| {
                            let mut items = Vec::with_capacity(l.plans.len());
                            for (p, key_opt) in l.plans.iter().zip(&l.plan_source_keys) {
                                let Some(key) = key_opt else {
                                    continue;
                                };
                                if let Some(&sid) = source_index.get(key)
                                    && let Some(Ok(Some(jpeg))) = fetched_tiles.get(&sid)
                                {
                                    items.push((
                                        p.target_tile.col,
                                        p.target_tile.row,
                                        Arc::clone(jpeg),
                                    ));
                                }
                            }
                            (l.layer_name.clone(), l.zoom, items)
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                // Decrement refcounts and drop tile bytes immediately when no remaining feature needs them.
                for &sid in &feature_unique_sids[prep_idx] {
                    tile_refcount[sid] = tile_refcount[sid].saturating_sub(1);
                    if tile_refcount[sid] == 0 {
                        fetched_tiles.remove(&sid);
                    }
                }

                if let Some(err) = fetch_err {
                    writer_set.spawn(async move { (group_idx, Err(err)) });
                    return;
                }

                let out_path = groups[group_idx].out_path.clone();
                let overwrite = groups[group_idx].overwrite;
                let sem = Arc::clone(&writer_sem);
                writer_set.spawn(async move {
                    let _permit = sem.acquire_owned().await.expect("writer semaphore closed");
                    let res = tokio::task::spawn_blocking(move || {
                        finalize_streaming_group_gpkg(&out_path, overwrite, &layers_payload)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(GehiError::io(format!(
                            "Batch GPKG finalize task panicked: {e}"
                        )))
                    });
                    (group_idx, res)
                });
            };

        // Immediately dispatch any features with 0 required tiles (e.g. all missing).
        for (prep_idx, &remaining) in remaining_tiles_by_feature.iter().enumerate() {
            if remaining == 0 {
                dispatch_ready_gpkg(
                    prep_idx,
                    &mut tile_refcount,
                    &mut fetched_tiles,
                    &mut writer_set,
                );
            }
        }

        let spawn_fetch = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                           sid: usize| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = Arc::clone(&wave_telemetry);
            let decode_sem = Arc::clone(&self.decode_sem);
            let base_override = self.config.base_url_override.clone();
            let ks = Arc::clone(&loaded.parsed.keystream);
            let (path, candidates) = global_sources[sid].clone();
            js.spawn(async move {
                let res = fetch_candidate_chain(
                    &egress,
                    &cache,
                    &telemetry,
                    Some(&job_tel),
                    &decode_sem,
                    base_override.as_deref(),
                    &path,
                    &candidates,
                    &ks,
                    false,
                )
                .await;
                (sid, res)
            });
        };

        while !fetch_set.is_empty()
            || !writer_set.is_empty()
            || next_source_idx < global_sources.len()
        {
            if is_cancelled(cancel.as_ref()) {
                fetch_set.abort_all();
                writer_set.abort_all();
                if let Some(ref led) = ledger {
                    let _ = led.write_failure_reports();
                }
                self.egress.persist_bbr_state(&self.cache);
                self.cache.flush().await?;
                return Err(GehiError::cancelled("Batch download cancelled"));
            }

            while next_source_idx < global_sources.len()
                && fetch_set.len() < max_in_flight
                && writer_set.len() < max_queued_writers
            {
                spawn_fetch(&mut fetch_set, next_source_idx);
                next_source_idx += 1;
            }

            tokio::select! {
                Some(joined) = fetch_set.join_next(), if !fetch_set.is_empty() => {
                    let (sid, outcome) = joined.map_err(|e| {
                        GehiError::network(format!("GPKG streaming fetch task join failure: {e}"))
                    })?;
                    if let Err(ref err) = outcome
                        && err.code == ErrorCode::Cancelled
                    {
                        fetch_set.abort_all();
                        writer_set.abort_all();
                        if let Some(ref led) = ledger {
                            let _ = led.write_failure_reports();
                        }
                        self.egress.persist_bbr_state(&self.cache);
                        self.cache.flush().await?;
                        return Err(err.clone());
                    }

                    let tile_bytes: Result<Option<Arc<Vec<u8>>>> =
                        outcome.map(|opt| opt.map(|(_rec, jpeg, _rgb, _cached)| jpeg));
                    if tile_refcount[sid] > 0 {
                        fetched_tiles.insert(sid, tile_bytes);
                    }

                    for &prep_idx in &source_consumers[sid] {
                        remaining_tiles_by_feature[prep_idx] =
                            remaining_tiles_by_feature[prep_idx].saturating_sub(1);
                        if remaining_tiles_by_feature[prep_idx] == 0 {
                            dispatch_ready_gpkg(
                                prep_idx,
                                &mut tile_refcount,
                                &mut fetched_tiles,
                                &mut writer_set,
                            );
                        }
                    }
                }
                Some(joined) = writer_set.join_next(), if !writer_set.is_empty() => {
                    let (group_idx, outcome) = joined.map_err(|e| {
                        GehiError::io(format!("Batch GPKG finalize task panicked: {e}"))
                    })?;
                    let group = &groups[group_idx];
                    match outcome {
                        Ok(report) => {
                            completed_groups += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: group.id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: group.out_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[group_idx] = Some(BatchGpkgTaskResult {
                                id: group.id.clone(),
                                out_path: group.out_path.clone(),
                                report: Some(report),
                                error: None,
                            });
                        }
                        Err(err) => {
                            failed_groups += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: group.id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: group.out_path.clone(),
                                    error_code: Some(err.code),
                                    error_message: Some(err.message.clone()),
                                    retryable: err.retryable,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[group_idx] = Some(BatchGpkgTaskResult {
                                id: group.id.clone(),
                                out_path: group.out_path.clone(),
                                report: None,
                                error: Some(err),
                            });
                        }
                    }

                    emit_progress(
                        progress.as_ref(),
                        ProgressPhase::WritingRaster,
                        completed_groups + failed_groups,
                        total_runnable,
                        failed_groups,
                        wave_telemetry.cached_tiles(),
                        wave_telemetry.bytes_downloaded(),
                        format!(
                            "Packed {}/{} GPKG groups ({} failed)",
                            completed_groups + failed_groups,
                            total_runnable,
                            failed_groups
                        ),
                    );
                }
            }
        }

        if let Some(ref led) = ledger {
            led.write_failure_reports()?;
        }

        self.egress.persist_bbr_state(&self.cache);
        self.cache.flush().await?;

        emit_progress(
            progress.as_ref(),
            ProgressPhase::Completed,
            total_runnable,
            total_runnable,
            failed_groups,
            0,
            0,
            format!("GPKG batch finished: {completed_groups} succeeded, {failed_groups} failed"),
        );

        Ok(results
            .into_iter()
            .map(|r| r.expect("every gpkg group populated"))
            .collect())
    }

    /// Executes a batch of MBTiles 1.3 (`.mbtiles`) pack tasks using the **Global Flattened Batch
    /// Scheduler** with persistent [`JobLedger`] (`job_state.jsonl`, `failed_tasks.jsonl`,
    /// `failed_tasks.csv`) and one-click resume:
    /// - Phase 1: ONE Joint BFS `qp-*` pass across all Keyhole tiles backing all runnable XYZ tiles.
    /// - Phase 2: Flattened concurrent tile fetch + decode waves across active tasks with parallel
    ///   Web Mercator XYZ PNG rendering and SQLite `.mbtiles` writing.
    pub async fn download_batch_mbtiles(
        &self,
        tasks: Vec<BatchDownloadTask>,
        batch_opts: &BatchOptions,
        cancel: Option<Arc<AtomicBool>>,
        progress: Option<ProgressCallback>,
    ) -> Result<Vec<BatchMbtilesTaskResult>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        check_cancelled(cancel.as_ref())?;
        validate_no_duplicate_batch_outputs(&tasks)?;

        let mut ledger = match batch_opts.job_dir.as_ref() {
            Some(dir) => Some(JobLedger::open(dir)?),
            None => None,
        };

        let task_count = tasks.len();
        let mut results: Vec<Option<BatchMbtilesTaskResult>> = vec![None; task_count];

        struct PreValidatedMbtiles {
            task_idx: usize,
            zoom: u8,
            target_date: PackedDate,
            match_policy: DateMatchPolicy,
            xyz_tiles: Vec<(WaybackTile, Vec<KeyholeTile>)>,
        }
        struct PreparedXyzEntry {
            tile: WaybackTile,
            plans: Vec<TilePlan>,
            plan_source_keys: Vec<Option<String>>,
        }
        struct PreparedMbtilesTask {
            task_idx: usize,
            zoom: u8,
            xyz_entries: Vec<PreparedXyzEntry>,
            unique_source_keys: Vec<String>,
        }

        let mut pre_validated: Vec<PreValidatedMbtiles> = Vec::new();
        let latest_sentinel = PackedDate::parse_iso("2099-12-31")?;

        for (idx, task) in tasks.iter().enumerate() {
            if let Some(ref led) = ledger
                && let Some(prev) = led.get(&task.id)
            {
                if prev.status == TaskLedgerStatus::Done
                    && std::fs::metadata(&task.out_path).is_ok_and(|m| m.len() > 0)
                {
                    results[idx] = Some(BatchMbtilesTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: None,
                    });
                    continue;
                }
                if batch_opts.retry_only_retryable
                    && prev.status == TaskLedgerStatus::Failed
                    && !prev.retryable
                {
                    results[idx] = Some(BatchMbtilesTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(GehiError::invalid_input(
                            prev.error_message
                                .clone()
                                .unwrap_or_else(|| "Skipped non-retryable failed task".to_owned()),
                        )),
                    });
                    continue;
                }
            }

            if let Some(ref mut led) = ledger {
                led.record(JobLedgerEntry {
                    task_id: task.id.clone(),
                    status: TaskLedgerStatus::Pending,
                    out_path: task.out_path.clone(),
                    error_code: None,
                    error_message: None,
                    retryable: true,
                    provenance: None,
                    updated_at_utc: Utc::now().to_rfc3339(),
                })?;
            }

            let zoom = task.zoom.min(WAYBACK_MAX_ZOOM);
            let validation = (|| -> Result<Vec<(WaybackTile, Vec<KeyholeTile>)>> {
                if !task.options.overwrite && task.out_path.exists() {
                    return Err(GehiError::io(format!(
                        "Refusing to overwrite existing output file '{}'",
                        task.out_path.display()
                    )));
                }
                let xyz_tiles = aoi_to_xyz_tiles(&task.aoi, zoom)?;
                if xyz_tiles.is_empty() {
                    return Err(GehiError::no_data(format!(
                        "AOI produced zero Web Mercator XYZ tiles at zoom {zoom}"
                    )));
                }
                if !task.options.force_no_limit
                    && let Some(limit) = task.options.max_tiles
                    && xyz_tiles.len() > limit
                {
                    return Err(GehiError::budget_exceeded(format!(
                        "AOI requires {} XYZ tiles at zoom {zoom}, exceeding max_tiles ({limit})",
                        xyz_tiles.len()
                    )));
                }
                let mut pairs = Vec::with_capacity(xyz_tiles.len());
                for t in xyz_tiles {
                    let b = xyz_tile_bounds(t.z, t.x, t.y)?;
                    let kh_tiles = Aoi::from_bbox(b).tiles_for_zoom(t.z)?;
                    pairs.push((t, kh_tiles));
                }
                Ok(pairs)
            })();

            match validation {
                Ok(xyz_tiles) => {
                    let (target_date, match_policy) = match task.options.target_date {
                        Some(d) => (d, task.options.match_policy),
                        None => (latest_sentinel, DateMatchPolicy::OnOrBefore),
                    };
                    pre_validated.push(PreValidatedMbtiles {
                        task_idx: idx,
                        zoom,
                        target_date,
                        match_policy,
                        xyz_tiles,
                    });
                }
                Err(err) => {
                    if let Some(ref mut led) = ledger {
                        led.record(JobLedgerEntry {
                            task_id: task.id.clone(),
                            status: TaskLedgerStatus::Failed,
                            out_path: task.out_path.clone(),
                            error_code: Some(err.code),
                            error_message: Some(err.message.clone()),
                            retryable: err.retryable,
                            provenance: None,
                            updated_at_utc: Utc::now().to_rfc3339(),
                        })?;
                    }
                    results[idx] = Some(BatchMbtilesTaskResult {
                        id: task.id.clone(),
                        out_path: task.out_path.clone(),
                        report: None,
                        error: Some(err),
                    });
                }
            }
        }

        if pre_validated.is_empty() {
            if let Some(ref led) = ledger {
                let _ = led.write_failure_reports();
            }
            self.cache.flush().await?;
            return Ok(results
                .into_iter()
                .map(|r| r.expect("every mbtiles task populated"))
                .collect());
        }

        // Phase 1: ONE Joint BFS `qp-*` pass across all Keyhole tiles backing all runnable XYZ tiles.
        let loaded = self.ensure_dbroot(false).await?;
        check_cancelled(cancel.as_ref())?;

        let mut all_unique_tiles_set: HashSet<String> = HashSet::new();
        let mut all_unique_tiles: Vec<KeyholeTile> = Vec::new();
        let xyz_fallback: u8 = 4;

        for pv in &pre_validated {
            for (_, kh_tiles) in &pv.xyz_tiles {
                for t in kh_tiles {
                    if all_unique_tiles_set.insert(t.path.clone()) {
                        all_unique_tiles.push(t.clone());
                    }
                }
            }
        }

        let joint_tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &all_unique_tiles,
            xyz_fallback,
            cancel.as_ref(),
        )
        .await?;
        check_cancelled(cancel.as_ref())?;

        let mut prepared_tasks: Vec<PreparedMbtilesTask> = Vec::with_capacity(pre_validated.len());
        for pv in pre_validated {
            let mut seen_keys: HashSet<String> = HashSet::new();
            let mut unique_source_keys: Vec<String> = Vec::new();
            let mut xyz_entries: Vec<PreparedXyzEntry> = Vec::with_capacity(pv.xyz_tiles.len());

            for (tile, kh_tiles) in pv.xyz_tiles {
                let plans = self
                    .resolve_tiles_from_tree(
                        &loaded.parsed,
                        &joint_tree,
                        &kh_tiles,
                        Some(pv.target_date),
                        pv.match_policy,
                        None,
                        xyz_fallback,
                        false,
                    )
                    .await?;
                let mut plan_source_keys: Vec<Option<String>> = vec![None; plans.len()];
                for (p_idx, p) in plans.iter().enumerate() {
                    if let Some(ref got) = p.got_tile
                        && !p.candidates.is_empty()
                    {
                        let key = source_fetch_key(&got.path, &p.candidates);
                        if seen_keys.insert(key.clone()) {
                            unique_source_keys.push(key.clone());
                        }
                        plan_source_keys[p_idx] = Some(key);
                    }
                }
                xyz_entries.push(PreparedXyzEntry {
                    tile,
                    plans,
                    plan_source_keys,
                });
            }

            prepared_tasks.push(PreparedMbtilesTask {
                task_idx: pv.task_idx,
                zoom: pv.zoom,
                xyz_entries,
                unique_source_keys,
            });
        }

        // Phase 2: Streaming Per-Feature Ready Flush for MBTiles!
        // Tiles arrive from ONE global flattened concurrent fetch + decode stream; the instant
        // a feature's remaining tile count hits 0, its decoded `Arc<RgbTile>` payloads are
        // extracted via zero-copy `Arc::clone`, `tile_refcount` is decremented (dropping tiles
        // immediately when refcount == 0), and PNG rendering + `.mbtiles` writing is dispatched
        // to a bounded `spawn_blocking` writer pool while HTTP downloads continue at full speed.
        let mut global_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut source_index: HashMap<String, usize> = HashMap::new();
        let mut source_consumers: Vec<Vec<usize>> = Vec::new();
        let mut tile_refcount: Vec<usize> = Vec::new();
        let mut feature_unique_sids: Vec<Vec<usize>> = Vec::with_capacity(prepared_tasks.len());
        let mut remaining_tiles_by_feature: Vec<usize> = Vec::with_capacity(prepared_tasks.len());

        for (prep_idx, prep) in prepared_tasks.iter().enumerate() {
            let mut sids_for_feature: Vec<usize> =
                Vec::with_capacity(prep.unique_source_keys.len());
            let mut seen_sids: HashSet<usize> =
                HashSet::with_capacity(prep.unique_source_keys.len());

            for entry in &prep.xyz_entries {
                for (p_idx, plan) in entry.plans.iter().enumerate() {
                    let Some(ref key) = entry.plan_source_keys[p_idx] else {
                        continue;
                    };
                    let sid = if let Some(&existing) = source_index.get(key) {
                        existing
                    } else if let Some(ref got) = plan.got_tile {
                        let new_sid = global_sources.len();
                        source_index.insert(key.clone(), new_sid);
                        global_sources.push((got.path.clone(), plan.candidates.clone()));
                        source_consumers.push(Vec::new());
                        tile_refcount.push(0);
                        new_sid
                    } else {
                        continue;
                    };

                    if seen_sids.insert(sid) {
                        sids_for_feature.push(sid);
                        source_consumers[sid].push(prep_idx);
                        tile_refcount[sid] += 1;
                    }
                }
            }

            remaining_tiles_by_feature.push(sids_for_feature.len());
            feature_unique_sids.push(sids_for_feature);
        }

        let max_in_flight = self.max_tile_in_flight();
        let max_queued_writers = batch_opts
            .max_active_tasks
            .clamp(MAX_CONCURRENT_WRITERS, 32);
        let writer_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WRITERS));
        let wave_telemetry = Arc::new(JobTelemetry::default());

        let mut fetched_tiles: HashMap<usize, Result<Option<Arc<RgbTile>>>> = HashMap::new();
        let mut fetch_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> = JoinSet::new();
        let mut writer_set: JoinSet<(usize, Result<MbtilesWriteReport>)> = JoinSet::new();
        let mut next_source_idx = 0usize;
        let mut completed_tasks = 0usize;
        let mut failed_tasks = 0usize;
        let total_runnable = prepared_tasks.len();

        let dispatch_ready_mbtiles = |prep_idx: usize,
                                      tile_refcount: &mut [usize],
                                      fetched_tiles: &mut HashMap<
            usize,
            Result<Option<Arc<RgbTile>>>,
        >,
                                      writer_set: &mut JoinSet<(
            usize,
            Result<MbtilesWriteReport>,
        )>| {
            let prep = &prepared_tasks[prep_idx];
            let task_idx = prep.task_idx;

            let mut fetch_err: Option<GehiError> = None;
            for &sid in &feature_unique_sids[prep_idx] {
                if let Some(Err(err)) = fetched_tiles.get(&sid) {
                    fetch_err = Some(err.clone());
                    break;
                }
            }

            let xyz_payload: Vec<MbtilesStreamingXyzPayload> = if fetch_err.is_none() {
                prep.xyz_entries
                    .iter()
                    .map(|e| {
                        let mut pairs = Vec::with_capacity(e.plans.len());
                        for (p, key_opt) in e.plans.iter().zip(&e.plan_source_keys) {
                            let Some(key) = key_opt else {
                                continue;
                            };
                            if let Some(&sid) = source_index.get(key)
                                && let Some(Ok(Some(rgb))) = fetched_tiles.get(&sid)
                            {
                                pairs.push((p.target_tile.clone(), Arc::clone(rgb)));
                            }
                        }
                        (e.tile, pairs)
                    })
                    .collect()
            } else {
                Vec::new()
            };

            // Decrement refcounts and evict decoded tiles immediately when refcount hits 0.
            for &sid in &feature_unique_sids[prep_idx] {
                tile_refcount[sid] = tile_refcount[sid].saturating_sub(1);
                if tile_refcount[sid] == 0 {
                    fetched_tiles.remove(&sid);
                }
            }

            if let Some(err) = fetch_err {
                writer_set.spawn(async move { (task_idx, Err(err)) });
                return;
            }

            let task = &tasks[task_idx];
            let out_path = task.out_path.clone();
            let name = task.id.clone();
            let overwrite = task.options.overwrite;
            let zoom = prep.zoom;
            let sem = Arc::clone(&writer_sem);
            writer_set.spawn(async move {
                let _permit = sem.acquire_owned().await.expect("writer semaphore closed");
                let res = tokio::task::spawn_blocking(move || {
                    finalize_streaming_task_mbtiles(&out_path, &name, zoom, overwrite, &xyz_payload)
                })
                .await
                .unwrap_or_else(|e| {
                    Err(GehiError::io(format!(
                        "Batch MBTiles finalize task panicked: {e}"
                    )))
                });
                (task_idx, res)
            });
        };

        for (prep_idx, &remaining) in remaining_tiles_by_feature.iter().enumerate() {
            if remaining == 0 {
                dispatch_ready_mbtiles(
                    prep_idx,
                    &mut tile_refcount,
                    &mut fetched_tiles,
                    &mut writer_set,
                );
            }
        }

        let spawn_fetch = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                           sid: usize| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = Arc::clone(&wave_telemetry);
            let decode_sem = Arc::clone(&self.decode_sem);
            let base_override = self.config.base_url_override.clone();
            let ks = Arc::clone(&loaded.parsed.keystream);
            let (path, candidates) = global_sources[sid].clone();
            js.spawn(async move {
                let res = fetch_candidate_chain(
                    &egress,
                    &cache,
                    &telemetry,
                    Some(&job_tel),
                    &decode_sem,
                    base_override.as_deref(),
                    &path,
                    &candidates,
                    &ks,
                    true,
                )
                .await;
                (sid, res)
            });
        };

        while !fetch_set.is_empty()
            || !writer_set.is_empty()
            || next_source_idx < global_sources.len()
        {
            if is_cancelled(cancel.as_ref()) {
                fetch_set.abort_all();
                writer_set.abort_all();
                if let Some(ref led) = ledger {
                    let _ = led.write_failure_reports();
                }
                self.egress.persist_bbr_state(&self.cache);
                self.cache.flush().await?;
                return Err(GehiError::cancelled("Batch download cancelled"));
            }

            while next_source_idx < global_sources.len()
                && fetch_set.len() < max_in_flight
                && writer_set.len() < max_queued_writers
            {
                spawn_fetch(&mut fetch_set, next_source_idx);
                next_source_idx += 1;
            }

            tokio::select! {
                Some(joined) = fetch_set.join_next(), if !fetch_set.is_empty() => {
                    let (sid, outcome) = joined.map_err(|e| {
                        GehiError::network(format!("MBTiles streaming fetch task join failure: {e}"))
                    })?;
                    if let Err(ref err) = outcome
                        && err.code == ErrorCode::Cancelled
                    {
                        fetch_set.abort_all();
                        writer_set.abort_all();
                        if let Some(ref led) = ledger {
                            let _ = led.write_failure_reports();
                        }
                        self.egress.persist_bbr_state(&self.cache);
                        self.cache.flush().await?;
                        return Err(err.clone());
                    }

                    let decoded_tile: Result<Option<Arc<RgbTile>>> =
                        outcome.map(|opt| opt.and_then(|(_rec, _jpeg, rgb, _cached)| rgb));
                    if tile_refcount[sid] > 0 {
                        fetched_tiles.insert(sid, decoded_tile);
                    }

                    for &prep_idx in &source_consumers[sid] {
                        remaining_tiles_by_feature[prep_idx] =
                            remaining_tiles_by_feature[prep_idx].saturating_sub(1);
                        if remaining_tiles_by_feature[prep_idx] == 0 {
                            dispatch_ready_mbtiles(
                                prep_idx,
                                &mut tile_refcount,
                                &mut fetched_tiles,
                                &mut writer_set,
                            );
                        }
                    }
                }
                Some(joined) = writer_set.join_next(), if !writer_set.is_empty() => {
                    let (task_idx, outcome) = joined.map_err(|e| {
                        GehiError::io(format!("Batch MBTiles finalize task panicked: {e}"))
                    })?;
                    let task = &tasks[task_idx];
                    match outcome {
                        Ok(report) => {
                            completed_tasks += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: task.id.clone(),
                                    status: TaskLedgerStatus::Done,
                                    out_path: task.out_path.clone(),
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchMbtilesTaskResult {
                                id: task.id.clone(),
                                out_path: task.out_path.clone(),
                                report: Some(report),
                                error: None,
                            });
                        }
                        Err(err) => {
                            failed_tasks += 1;
                            if let Some(ref mut led) = ledger {
                                led.record(JobLedgerEntry {
                                    task_id: task.id.clone(),
                                    status: TaskLedgerStatus::Failed,
                                    out_path: task.out_path.clone(),
                                    error_code: Some(err.code),
                                    error_message: Some(err.message.clone()),
                                    retryable: err.retryable,
                                    provenance: None,
                                    updated_at_utc: Utc::now().to_rfc3339(),
                                })?;
                            }
                            results[task_idx] = Some(BatchMbtilesTaskResult {
                                id: task.id.clone(),
                                out_path: task.out_path.clone(),
                                report: None,
                                error: Some(err),
                            });
                        }
                    }

                    emit_progress(
                        progress.as_ref(),
                        ProgressPhase::WritingRaster,
                        completed_tasks + failed_tasks,
                        total_runnable,
                        failed_tasks,
                        wave_telemetry.cached_tiles(),
                        wave_telemetry.bytes_downloaded(),
                        format!(
                            "Packed {}/{} MBTiles tasks ({} failed)",
                            completed_tasks + failed_tasks,
                            total_runnable,
                            failed_tasks
                        ),
                    );
                }
            }
        }

        if let Some(ref led) = ledger {
            led.write_failure_reports()?;
        }

        self.egress.persist_bbr_state(&self.cache);
        self.cache.flush().await?;

        Ok(results
            .into_iter()
            .map(|r| r.expect("every mbtiles task populated"))
            .collect())
    }
}

#[derive(Clone)]
struct DecodedSourceTile {
    record: DatedTileRecord,
    rgb: Arc<RgbTile>,
    from_cache: bool,
}

#[allow(clippy::too_many_arguments)]
fn finalize_streaming_task_geotiff(
    task: &BatchDownloadTask,
    grid: RasterGridSpec,
    plans: &[TilePlan],
    plan_sids: &[Option<usize>],
    task_tiles: &HashMap<usize, Option<DecodedSourceTile>>,
    dbroot: &crate::proto::DbRoot,
    gdalwarp_bin: Option<&Path>,
    max_raster_bytes: u64,
    started: Instant,
) -> Result<DownloadReport> {
    let opts = &task.options;
    let total_tiles = plans.len();
    let resolved_tiles = plans.iter().filter(|p| p.record.is_some()).count();
    let fallback_zoom_tiles = plans
        .iter()
        .filter(|p| p.record.is_some() && p.is_fallback_zoom)
        .count();

    let mut unique_urls_set: HashSet<String> = HashSet::new();
    for p in plans {
        if let Some(ref url) = p.url {
            unique_urls_set.insert(url.clone());
        }
    }
    let unique_urls = unique_urls_set.len();
    let dedup_saved = resolved_tiles.saturating_sub(unique_urls);

    let mut plans_by_row: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, plan) in plans.iter().enumerate() {
        plans_by_row
            .entry(plan.target_tile.row)
            .or_default()
            .push(idx);
    }

    let writer_opts = GeoTiffWriterOptions {
        compression: opts.compression,
        alpha: opts.alpha,
        bigtiff: opts.bigtiff,
        world_file: opts.world_file,
    };
    let mut writer = StreamingGeoTiffWriter::create(&task.out_path, grid, writer_opts)?;
    let bands = writer.bands();
    let clip_aoi = if opts.clip_to_aoi && matches!(task.aoi, Aoi::Geometry { .. }) {
        Some(&task.aoi)
    } else {
        None
    };

    let mut preview_acc = match opts.preview_png.as_ref() {
        Some(_) => Some(PreviewAccumulator::new(
            grid,
            bands,
            opts.preview_max_edge,
            max_raster_bytes,
        )?),
        None => None,
    };

    let mut seen_target_plans: HashSet<usize> = HashSet::with_capacity(total_tiles);
    let mut seen_fetched_sids: HashSet<usize> = HashSet::new();
    let mut actual_date_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut used_providers: BTreeMap<u32, String> = BTreeMap::new();
    let mut exact_date_tiles = 0usize;
    let mut runtime_missing_tiles = total_tiles.saturating_sub(resolved_tiles);
    let mut downloaded_tiles = 0usize;

    for stripe_row in 0..grid.tiles_down() {
        let mut cropped_tiles: Vec<(KeyholeTile, Arc<RgbTile>)> = Vec::new();
        if let Some((row_min, row_max)) = grid.stripe_keyhole_row_range(stripe_row) {
            for row in row_min..=row_max {
                let Some(indices) = plans_by_row.get(&row) else {
                    continue;
                };
                for &plan_idx in indices {
                    let plan = &plans[plan_idx];
                    let Some(ref got_tile) = plan.got_tile else {
                        continue;
                    };
                    let Some(sid) = plan_sids[plan_idx] else {
                        continue;
                    };
                    let first_visit = seen_target_plans.insert(plan_idx);

                    match task_tiles.get(&sid).and_then(|opt| opt.as_ref()) {
                        Some(decoded) => {
                            if seen_fetched_sids.insert(sid) && !decoded.from_cache {
                                downloaded_tiles += 1;
                            }
                            if first_visit {
                                let iso = decoded.record.packed_date.to_iso();
                                *actual_date_counts.entry(iso).or_insert(0) += 1;
                                if opts
                                    .target_date
                                    .is_none_or(|td| td == decoded.record.packed_date)
                                {
                                    exact_date_tiles += 1;
                                }
                                if decoded.record.provider != 0
                                    && let Some(copy) =
                                        dbroot.providers.get(&decoded.record.provider)
                                {
                                    used_providers
                                        .entry(decoded.record.provider)
                                        .or_insert_with(|| copy.clone());
                                }
                            }
                            let rgb = if got_tile.level < plan.target_tile.level {
                                Arc::new(crop_and_upscale_parent(
                                    decoded.rgb.as_slice(),
                                    got_tile,
                                    &plan.target_tile,
                                    opts.resample_mode,
                                )?)
                            } else {
                                Arc::clone(&decoded.rgb)
                            };
                            cropped_tiles.push((plan.target_tile.clone(), rgb));
                        }
                        None => {
                            if first_visit {
                                runtime_missing_tiles += 1;
                            }
                        }
                    }
                }
            }
        }

        let tile_refs: Vec<(KeyholeTile, &RgbTile)> = cropped_tiles
            .iter()
            .map(|(t, rgb)| (t.clone(), rgb.as_ref()))
            .collect();
        writer.write_stripe_from_tiles(stripe_row, &tile_refs, clip_aoi)?;
        if let Some(ref mut acc) = preview_acc {
            acc.ingest_stripe(stripe_row, &tile_refs, clip_aoi);
        }
    }

    let write_report = writer.finish_with_overwrite(opts.overwrite)?;

    let mut final_crs = write_report.crs.clone();
    let mut final_width = write_report.width;
    let mut final_height = write_report.height;
    let mut final_geotransform = write_report.geotransform;
    let mut final_bounds = grid.bounds();
    let mut final_bytes = write_report.bytes_written;
    let mut world_file_path = write_report.world_file_path;

    if let Some(ref target_crs) = opts.target_crs {
        let trimmed = target_crs.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("EPSG:4326") {
            reproject_with_gdalwarp(&task.out_path, &task.out_path, trimmed, gdalwarp_bin)?;
            let meta = inspect_geotiff_metadata(&task.out_path, gdalwarp_bin)?;
            if opts.world_file {
                world_file_path = Some(write_world_file_from_geotransform(
                    &task.out_path,
                    &meta.geotransform,
                    true,
                )?);
            }
            final_crs = trimmed.to_owned();
            final_width = meta.width;
            final_height = meta.height;
            final_geotransform = meta.geotransform;
            final_bounds = meta.bounds;
            final_bytes = std::fs::metadata(&task.out_path)
                .map(|m| m.len())
                .unwrap_or(final_bytes);
        }
    }

    let preview_png_path =
        if let (Some(preview_path), Some(acc)) = (opts.preview_png.as_ref(), preview_acc) {
            write_preview_png_with_overwrite(
                preview_path,
                &acc.data,
                acc.width,
                acc.height,
                acc.bands,
                opts.preview_max_edge.max(1),
                opts.overwrite,
            )?;
            Some(preview_path.clone())
        } else {
            None
        };

    let fetched_or_resolved = total_tiles.saturating_sub(runtime_missing_tiles);
    let exact_date_ratio = if fetched_or_resolved == 0 {
        0.0
    } else {
        exact_date_tiles as f64 / fetched_or_resolved as f64
    };
    let cached_tiles = fetched_or_resolved.saturating_sub(downloaded_tiles);
    let actual_dates: Vec<String> = actual_date_counts.keys().cloned().collect();

    let provenance = ProvenanceReport {
        tool: "gehi".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at_utc: Utc::now().to_rfc3339(),
        dbroot_id: dbroot.root_id.clone(),
        quadtree_version: dbroot.quadtree_version,
        zoom: task.zoom,
        target_date: opts.target_date.map(PackedDate::to_iso),
        match_policy: opts.match_policy,
        bounds: final_bounds,
        crs: final_crs.clone(),
        geotransform: final_geotransform,
        width: final_width,
        height: final_height,
        bands: write_report.bands,
        total_tiles,
        downloaded_tiles,
        cached_tiles,
        missing_tiles: runtime_missing_tiles,
        fallback_zoom_tiles,
        unique_urls,
        dedup_saved,
        exact_date_ratio,
        actual_date_counts,
        providers: used_providers,
    };

    let provenance_path = if opts.write_provenance || opts.provenance_path.is_some() {
        let dest = opts
            .provenance_path
            .clone()
            .unwrap_or_else(|| task.out_path.with_extension("provenance.json"));
        write_json_atomic(&dest, &provenance, opts.overwrite)?;
        Some(dest)
    } else {
        None
    };

    Ok(DownloadReport {
        out_path: task.out_path.clone(),
        crs: final_crs,
        width: final_width,
        height: final_height,
        bands: write_report.bands,
        bytes_written: final_bytes,
        geotransform: final_geotransform,
        bounds: final_bounds,
        total_tiles,
        resolved_tiles,
        downloaded_tiles,
        cached_tiles,
        missing_tiles: runtime_missing_tiles,
        fallback_zoom_tiles,
        unique_urls,
        dedup_saved,
        exact_date_ratio,
        actual_dates,
        world_file_path,
        preview_png_path,
        provenance_path,
        provenance,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn finalize_streaming_group_gpkg(
    out_path: &Path,
    overwrite: bool,
    layers_data: &[GpkgStreamingLayerPayload],
) -> Result<GpkgWriteReport> {
    let mut writer = GpkgRasterWriter::create(out_path, overwrite)?;
    for (layer_name, zoom, items) in layers_data {
        let mut refs: Vec<(u32, u32, &[u8])> = Vec::with_capacity(items.len());
        for (col, kh_row, jpeg) in items {
            let gpkg_row = keyhole_row_to_gpkg_row(*zoom, *kh_row)?;
            refs.push((*col, gpkg_row, jpeg.as_slice()));
        }
        if refs.is_empty() {
            return Err(GehiError::no_data(format!(
                "No Google Earth tiles available for GPKG layer '{layer_name}' at zoom {zoom}"
            )));
        }
        writer.add_layer(layer_name, GpkgTileCrs::Epsg4326Keyhole, *zoom, &refs)?;
    }
    writer.finish()
}

fn finalize_streaming_task_mbtiles(
    out_path: &Path,
    name: &str,
    zoom: u8,
    overwrite: bool,
    xyz_data: &[MbtilesStreamingXyzPayload],
) -> Result<MbtilesWriteReport> {
    let mut rendered: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(xyz_data.len());
    for (tile, pairs) in xyz_data {
        let decoded_pairs: Vec<(KeyholeTile, &RgbTile)> = pairs
            .iter()
            .map(|(kh_tile, rgb)| (kh_tile.clone(), rgb.as_ref()))
            .collect();
        let rgba = render_xyz_rgba(tile.z, tile.x, tile.y, &decoded_pairs)?;
        let png_bytes = encode_rgba_png(&rgba, TILE_SIZE as u32, TILE_SIZE as u32)?;
        rendered.push((tile.x, tile.y, png_bytes));
    }

    let mut writer = MbtilesWriter::create(
        out_path,
        MbtilesOptions {
            name: name.to_owned(),
            format: Some("png".to_owned()),
            description: Some("Google Earth Historical Imagery via GEHi".to_owned()),
            overwrite,
        },
    )?;
    let refs: Vec<(u32, u32, &[u8])> = rendered
        .iter()
        .map(|(x, y, b)| (*x, *y, b.as_slice()))
        .collect();
    writer.add_tiles(zoom, &refs)?;
    writer.finish()
}

fn validate_no_duplicate_batch_outputs(tasks: &[BatchDownloadTask]) -> Result<()> {
    let mut seen: HashMap<String, &str> = HashMap::with_capacity(tasks.len());
    for task in tasks {
        let key = normalize_path_key(&task.out_path);
        if let Some(prev_id) = seen.insert(key, task.id.as_str()) {
            return Err(GehiError::invalid_input(format!(
                "Duplicate output path '{}' shared by batch tasks '{}' and '{}'",
                task.out_path.display(),
                prev_id,
                task.id
            ))
            .with_hint("Ensure every batch task writes to a unique out_path."));
        }
    }
    Ok(())
}

fn normalize_path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}
