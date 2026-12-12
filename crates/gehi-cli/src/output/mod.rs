mod progress;
mod text;

pub use progress::{ProgressMode, build_progress_callback, resolve_progress_mode};

use clap::ValueEnum;
use gehi_core::export::{CogReport, GpkgWriteReport, MbtilesWriteReport};
use gehi_core::provider::{WaybackDateCoverage, WaybackDownloadReport, WaybackRelease};
use gehi_core::{
    AvailabilityResult, BBox, CacheStats, CatalogEntry, CatalogFeatureSummary, DoctorReport,
    DownloadPlan, DownloadReport, DumpReport, EngineMetrics, GehiError, PointQueryResult,
    PruneReport,
};
use serde::Serialize;
use std::io::{self, Write};
use std::path::PathBuf;

pub const SCHEMA_VERSION: &str = "1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorEnvelope {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub hint: String,
    pub details: Option<serde_json::Value>,
}

impl From<&GehiError> for ErrorEnvelope {
    fn from(err: &GehiError) -> Self {
        Self {
            code: err.code.as_str().to_owned(),
            message: err.message.clone(),
            retryable: err.retryable,
            hint: err.hint.clone(),
            details: err.details.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandTelemetry {
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineMetrics>,
}

#[derive(Debug, Serialize)]
pub struct Envelope<T: Serialize> {
    pub ok: bool,
    pub schema_version: &'static str,
    pub command: String,
    pub data: Option<T>,
    pub warnings: Vec<String>,
    pub error: Option<ErrorEnvelope>,
    pub telemetry: CommandTelemetry,
}

/// CLI wrapper around `AvailabilityResult` that includes `geojson_path` when written to disk.
#[derive(Debug, Clone, Serialize)]
pub struct DatesAoiOutput {
    #[serde(flatten)]
    pub availability: AvailabilityResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson_path: Option<PathBuf>,
}

/// CLI wrapper around `PointQueryResult` with optional GeoJSON output path.
#[derive(Debug, Clone, Serialize)]
pub struct DatesPointOutput {
    #[serde(flatten)]
    pub point: PointQueryResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson_path: Option<PathBuf>,
}

/// Unified date record for `--source all` queries merging Google Earth + Esri Wayback.
#[derive(Debug, Clone, Serialize)]
pub struct UnifiedDateRecord {
    pub source: String,
    pub date: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tile_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_num: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<u32>,
}

/// Output for `gehi dates --source wayback`.
#[derive(Debug, Clone, Serialize)]
pub struct DatesWaybackOutput {
    pub source: String,
    pub zoom: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub point: Option<[f64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<BBox>,
    pub all_dates: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub releases: Vec<WaybackRelease>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dates: Vec<WaybackDateCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson_path: Option<PathBuf>,
}

/// Output for `gehi dates --source all` (unified Google Earth + Esri Wayback).
#[derive(Debug, Clone, Serialize)]
pub struct DatesUnifiedOutput {
    pub source: String,
    pub zoom: Option<u8>,
    pub all_dates: Vec<String>,
    pub records: Vec<UnifiedDateRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_point: Option<PointQueryResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_aoi: Option<AvailabilityResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wayback_releases: Vec<WaybackRelease>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wayback_dates: Vec<WaybackDateCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson_path: Option<PathBuf>,
}

/// Structured output for `gehi catalog`.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogOutput {
    pub source: String,
    pub zoom: u8,
    pub features_count: usize,
    pub records_count: usize,
    pub total_tiles_unique: usize,
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csv_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_path: Option<PathBuf>,
    pub features: Vec<CatalogFeatureSummary>,
    pub records: Vec<CatalogEntry>,
}

/// Dry-run plan for `--source wayback`.
#[derive(Debug, Clone, Serialize)]
pub struct PlanWaybackOutput {
    pub source: String,
    pub zoom: u8,
    pub target_date: Option<String>,
    pub matched_release_num: u32,
    pub matched_release_date: String,
    pub matched_item_title: String,
    pub total_tiles: usize,
    pub estimated_bytes: u64,
    pub raster_width: u32,
    pub raster_height: u32,
    pub bounds: BBox,
    pub crs: String,
}

/// Dry-run plan for `--source all`.
#[derive(Debug, Clone, Serialize)]
pub struct PlanMultiSourceOutput {
    pub source: String,
    pub google: DownloadPlan,
    pub wayback: PlanWaybackOutput,
}

/// Single download output wrapping GeoTIFF report plus optional COG/overviews report.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadSingleOutput {
    #[serde(flatten)]
    pub report: DownloadReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cog: Option<CogReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stac_path: Option<PathBuf>,
}

/// Output for `gehi download --source wayback --pack tif`.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadWaybackOutput {
    pub source: String,
    #[serde(flatten)]
    pub report: WaybackDownloadReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cog: Option<CogReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stac_path: Option<PathBuf>,
}

/// Output for `gehi download --pack gpkg`.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadGpkgOutput {
    pub source: String,
    pub pack: String,
    #[serde(flatten)]
    pub report: GpkgWriteReport,
}

/// Output for `gehi download --pack mbtiles`.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadMbtilesOutput {
    pub source: String,
    pub pack: String,
    #[serde(flatten)]
    pub report: MbtilesWriteReport,
}

/// Single task result serialized with `ErrorEnvelope` so error codes always use `GEHI_*`.
#[derive(Debug, Clone, Serialize)]
pub struct CliBatchTaskResult {
    pub id: String,
    pub ok: bool,
    pub out_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<DownloadReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wayback_report: Option<WaybackDownloadReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpkg_report: Option<GpkgWriteReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mbtiles_report: Option<MbtilesWriteReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cog: Option<CogReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorEnvelope>,
}

/// Summary for `gehi batch` and multi-date `gehi download`.
#[derive(Debug, Clone, Serialize)]
pub struct MultiDownloadOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_tasks_jsonl: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_tasks_csv: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stac_collection_path: Option<PathBuf>,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub results: Vec<CliBatchTaskResult>,
}

/// Summary for `gehi cache clear`.
#[derive(Debug, Clone, Serialize)]
pub struct CacheClearOutput {
    pub scope: String,
    pub cleared: bool,
    pub dir: PathBuf,
}

/// Unified command output payload enabling both JSON envelope and `--format text` rendering.
#[derive(Debug, Clone)]
pub enum CommandOutput {
    Doctor(DoctorReport),
    DatesPoint(DatesPointOutput),
    DatesAoi(DatesAoiOutput),
    DatesWayback(DatesWaybackOutput),
    DatesUnified(DatesUnifiedOutput),
    Catalog(CatalogOutput),
    Plan(DownloadPlan),
    PlanWayback(PlanWaybackOutput),
    PlanMultiSource(Box<PlanMultiSourceOutput>),
    DownloadSingle(Box<DownloadSingleOutput>),
    DownloadWayback(Box<DownloadWaybackOutput>),
    DownloadGpkg(DownloadGpkgOutput),
    DownloadMbtiles(DownloadMbtilesOutput),
    DownloadMulti(MultiDownloadOutput),
    Batch(MultiDownloadOutput),
    Dump(DumpReport),
    CacheStats(CacheStats),
    CachePrune(PruneReport),
    CacheClear(CacheClearOutput),
}

impl CommandOutput {
    pub fn to_json_value(&self) -> serde_json::Result<serde_json::Value> {
        match self {
            Self::Doctor(v) => serde_json::to_value(v),
            Self::DatesPoint(v) => serde_json::to_value(v),
            Self::DatesAoi(v) => serde_json::to_value(v),
            Self::DatesWayback(v) => serde_json::to_value(v),
            Self::DatesUnified(v) => serde_json::to_value(v),
            Self::Catalog(v) => serde_json::to_value(v),
            Self::Plan(v) => serde_json::to_value(v),
            Self::PlanWayback(v) => serde_json::to_value(v),
            Self::PlanMultiSource(v) => serde_json::to_value(v),
            Self::DownloadSingle(v) => serde_json::to_value(v),
            Self::DownloadWayback(v) => serde_json::to_value(v),
            Self::DownloadGpkg(v) => serde_json::to_value(v),
            Self::DownloadMbtiles(v) => serde_json::to_value(v),
            Self::DownloadMulti(v) => serde_json::to_value(v),
            Self::Batch(v) => serde_json::to_value(v),
            Self::Dump(v) => serde_json::to_value(v),
            Self::CacheStats(v) => serde_json::to_value(v),
            Self::CachePrune(v) => serde_json::to_value(v),
            Self::CacheClear(v) => serde_json::to_value(v),
        }
    }

    pub fn format_text(&self) -> String {
        text::format_command_output(self)
    }
}

pub fn emit_success(
    format: OutputFormat,
    command: &str,
    output: &CommandOutput,
    warnings: Vec<String>,
    telemetry: CommandTelemetry,
) {
    match format {
        OutputFormat::Json => {
            let data = output
                .to_json_value()
                .unwrap_or_else(|e| serde_json::json!({ "serialization_error": e.to_string() }));
            let env = Envelope {
                ok: true,
                schema_version: SCHEMA_VERSION,
                command: command.to_owned(),
                data: Some(data),
                warnings,
                error: None,
                telemetry,
            };
            write_json_stdout(&env);
        }
        OutputFormat::Text => {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{}", output.format_text());
            for w in &warnings {
                let _ = writeln!(stdout, "Warning: {w}");
            }
            let _ = writeln!(stdout, "Elapsed: {} ms", telemetry.elapsed_ms);
        }
    }
}

pub fn emit_error(
    format: OutputFormat,
    command: &str,
    err: &GehiError,
    warnings: Vec<String>,
    telemetry: CommandTelemetry,
) {
    match format {
        OutputFormat::Json => {
            let env: Envelope<serde_json::Value> = Envelope {
                ok: false,
                schema_version: SCHEMA_VERSION,
                command: command.to_owned(),
                data: None,
                warnings,
                error: Some(ErrorEnvelope::from(err)),
                telemetry,
            };
            write_json_stdout(&env);
        }
        OutputFormat::Text => {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "Error [{}]: {}", err.code.as_str(), err.message);
            if !err.hint.is_empty() {
                let _ = writeln!(stderr, "Hint: {}", err.hint);
            }
            if let Some(ref details) = err.details {
                let _ = writeln!(stderr, "Details: {details}");
            }
            for w in &warnings {
                let _ = writeln!(stderr, "Warning: {w}");
            }
        }
    }
}

fn write_json_stdout<T: Serialize>(value: &T) {
    let mut stdout = io::stdout().lock();
    if let Ok(serialized) = serde_json::to_string(value) {
        let _ = writeln!(stdout, "{serialized}");
        let _ = stdout.flush();
    }
}
