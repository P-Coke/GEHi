//! Global Flattened Batch Scheduler, Job Ledger (`job_state.jsonl` + `failed_tasks.*`),
//! and One-Click Resume (`engine/batch`).
//!
//! Saturates single & multi-proxy HTTP/2 bandwidth even for 100+ tiny polygons × multi-date:
//! - **Phase 1**: Joint BFS `qp-*` packet pass across ALL runnable tasks in the batch.
//! - **Phase 2**: Keeps up to `max_active_tasks` (RAM-bounded `<= 512 MiB`) active simultaneously,
//!   feeding ALL unique tile URLs across active tasks into ONE global concurrent fetch + decode
//!   stream with `Arc<RgbTile>` fan-out so shared URLs are fetched & decoded strictly ONCE.

mod geotiff;
mod ledger;
mod pack;

pub use ledger::{JobLedger, JobLedgerEntry, TaskLedgerStatus};

use crate::engine::config::ResolveOptions;
use crate::engine::types::BatchDownloadTask;
use crate::error::{GehiError, Result};
use crate::export::{GpkgWriteReport, MbtilesWriteReport};
use crate::proto::DatedTileRecord;
use crate::provider::WaybackTile;
use crate::raster::{DEFAULT_MAX_RASTER_BYTES, RgbTile, TILE_SIZE};
use crate::tile::{Aoi, KeyholeTile};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) const DECODED_TILE_BYTES: u64 = (TILE_SIZE * TILE_SIZE * 3) as u64;
pub(super) const MAX_CONCURRENT_WRITERS: usize = 8;

pub(super) type GpkgStreamingLayerPayload = (String, u8, Vec<(u32, u32, Arc<Vec<u8>>)>);
pub(super) type MbtilesStreamingXyzPayload = (WaybackTile, Vec<(KeyholeTile, Arc<RgbTile>)>);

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

/// Per-group outcome returned by [`crate::engine::GehiEngine::download_batch_gpkg`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchGpkgTaskResult {
    pub id: String,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<GpkgWriteReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<GehiError>,
}

/// Per-task outcome returned by [`crate::engine::GehiEngine::download_batch_mbtiles`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchMbtilesTaskResult {
    pub id: String,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<MbtilesWriteReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<GehiError>,
}

/// Configuration for [`crate::engine::GehiEngine::download_batch_with_options`].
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

#[derive(Clone)]
pub(super) struct DecodedSourceTile {
    pub(super) record: DatedTileRecord,
    pub(super) rgb: Arc<RgbTile>,
    pub(super) from_cache: bool,
}

pub(super) fn validate_no_duplicate_batch_outputs(tasks: &[BatchDownloadTask]) -> Result<()> {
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

pub(super) fn normalize_path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}
