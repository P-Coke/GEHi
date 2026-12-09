use clap::ValueEnum;
use gehi_core::export::{CogReport, GpkgWriteReport, MbtilesWriteReport};
use gehi_core::provider::{WaybackDateCoverage, WaybackDownloadReport, WaybackRelease};
use gehi_core::{
    AvailabilityResult, BBox, CacheStats, CatalogEntry, CatalogFeatureSummary, DoctorReport,
    DownloadPlan, DownloadReport, DumpReport, EngineMetrics, GehiError, PointQueryResult,
    ProgressCallback, ProgressEvent, ProgressPhase, PruneReport,
};
use serde::Serialize;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SCHEMA_VERSION: &str = "1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    None,
    Jsonl,
    Bar,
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
}

/// Output for `gehi download --source wayback --pack tif`.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadWaybackOutput {
    pub source: String,
    #[serde(flatten)]
    pub report: WaybackDownloadReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cog: Option<CogReport>,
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
        match self {
            Self::Doctor(r) => format_doctor_text(r),
            Self::DatesPoint(r) => format_dates_point_text(r),
            Self::DatesAoi(r) => format_dates_aoi_text(r),
            Self::DatesWayback(r) => format_dates_wayback_text(r),
            Self::DatesUnified(r) => format_dates_unified_text(r),
            Self::Catalog(r) => format_catalog_text(r),
            Self::Plan(p) => format_plan_text(p),
            Self::PlanWayback(p) => format_plan_wayback_text(p),
            Self::PlanMultiSource(p) => format!(
                "{}\n\n{}",
                format_plan_text(&p.google),
                format_plan_wayback_text(&p.wayback)
            ),
            Self::DownloadSingle(r) => format_download_text(r),
            Self::DownloadWayback(r) => format_download_wayback_text(r),
            Self::DownloadGpkg(r) => format_download_gpkg_text(r),
            Self::DownloadMbtiles(r) => format_download_mbtiles_text(r),
            Self::DownloadMulti(m) => format_multi_text("Download", m),
            Self::Batch(m) => format_multi_text("Batch", m),
            Self::Dump(r) => format_dump_text(r),
            Self::CacheStats(s) => format_cache_stats_text(s),
            Self::CachePrune(p) => format_cache_prune_text(p),
            Self::CacheClear(c) => format_cache_clear_text(c),
        }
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

/// Resolves the effective progress mode (never emits ANSI `\r` spam when stderr is not a TTY).
pub fn resolve_progress_mode(explicit: Option<ProgressMode>) -> ProgressMode {
    let stderr_is_tty = io::stderr().is_terminal();
    match explicit {
        Some(ProgressMode::None) => ProgressMode::None,
        Some(ProgressMode::Jsonl) => ProgressMode::Jsonl,
        Some(ProgressMode::Bar) => {
            if stderr_is_tty {
                ProgressMode::Bar
            } else {
                ProgressMode::Jsonl
            }
        }
        None => {
            if stderr_is_tty {
                ProgressMode::Bar
            } else {
                ProgressMode::None
            }
        }
    }
}

struct ProgressState {
    last_emit: Option<Instant>,
    last_phase: Option<ProgressPhase>,
}

/// Builds a stderr-only `ProgressCallback` for long-running engine operations.
pub fn build_progress_callback(mode: ProgressMode) -> Option<ProgressCallback> {
    if mode == ProgressMode::None {
        return None;
    }

    let state = Arc::new(Mutex::new(ProgressState {
        last_emit: None,
        last_phase: None,
    }));
    let min_interval = match mode {
        ProgressMode::Jsonl => Duration::from_millis(500),
        ProgressMode::Bar => Duration::from_millis(120),
        ProgressMode::None => return None,
    };

    Some(Arc::new(move |ev: ProgressEvent| {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let phase_changed = guard.last_phase != Some(ev.phase);
        let finished =
            ev.phase == ProgressPhase::Completed || (ev.total > 0 && ev.completed >= ev.total);
        let throttle_ok = guard
            .last_emit
            .is_none_or(|prev| now.duration_since(prev) >= min_interval);

        if !phase_changed && !finished && !throttle_ok {
            return;
        }
        guard.last_emit = Some(now);
        guard.last_phase = Some(ev.phase);
        drop(guard);

        let mut stderr = io::stderr().lock();
        match mode {
            ProgressMode::Jsonl => {
                let line = serde_json::json!({
                    "type": "progress",
                    "phase": ev.phase,
                    "completed": ev.completed,
                    "total": ev.total,
                    "failed": ev.failed,
                    "cached": ev.cached,
                    "bytes_downloaded": ev.bytes_downloaded,
                    "message": ev.message,
                });
                let _ = writeln!(stderr, "{line}");
                let _ = stderr.flush();
            }
            ProgressMode::Bar => {
                let pct = if ev.total > 0 {
                    ((ev.completed.min(ev.total) as f64 / ev.total as f64) * 100.0).round() as u32
                } else {
                    0
                };
                let filled = ((pct as usize) * 20) / 100;
                let bar = format!("{}{}", "#".repeat(filled), "-".repeat(20 - filled));
                let _ = write!(
                    stderr,
                    "\r[{bar}] {pct:>3}% ({}/{}) cached={} failed={} {:.2} MB | {}   ",
                    ev.completed,
                    ev.total,
                    ev.cached,
                    ev.failed,
                    ev.bytes_downloaded as f64 / (1024.0 * 1024.0),
                    ev.message
                );
                if ev.phase == ProgressPhase::Completed {
                    let _ = writeln!(stderr);
                }
                let _ = stderr.flush();
            }
            ProgressMode::None => {}
        }
    }))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_doctor_text(r: &DoctorReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "GEHi Doctor: {}\n",
        if r.healthy { "HEALTHY" } else { "UNHEALTHY" }
    ));
    out.push_str(&format!("  RTT: {:.1} ms\n", r.rtt_ms));
    match &r.dbroot {
        Some(db) => {
            out.push_str(&format!(
                "  dbRoot.v5: ok (root_id={}, epoch={}, providers={}, cached={})\n",
                db.root_id, db.quadtree_version, db.provider_count, db.from_cache
            ));
        }
        None => {
            out.push_str(&format!(
                "  dbRoot.v5: FAILED ({})\n",
                r.dbroot_error.as_deref().unwrap_or("unknown error")
            ));
        }
    }
    out.push_str(&format!("  Egresses: {}\n", r.egress_count));
    for eg in &r.egress_metrics {
        out.push_str(&format!(
            "    - {} (window={}, rtt_ewma={:.1}ms, reqs={}, throttles={})\n",
            eg.name, eg.window, eg.rtt_ewma_ms, eg.total_requests, eg.throttle_events
        ));
    }
    out.push_str(&format!(
        "  Cache: mode={:?}, dir={}\n",
        r.cache_stats.mode,
        r.cache_stats.dir.display()
    ));
    if let Some(ref meta) = r.cache_stats.l2_meta {
        out.push_str(&format!(
            "    L2 meta.sqlite: {} entries, {}\n",
            meta.entries,
            format_bytes(meta.file_bytes)
        ));
    }
    if let Some(ref tiles) = r.cache_stats.l3_tiles {
        out.push_str(&format!(
            "    L3 tiles.sqlite: {} entries, {}\n",
            tiles.entries,
            format_bytes(tiles.file_bytes)
        ));
    } else {
        out.push_str("    L3 tiles.sqlite: disabled\n");
    }
    match &r.gdalwarp_path {
        Some(p) => out.push_str(&format!("  gdalwarp: {}", p.display())),
        None => out.push_str("  gdalwarp: not found (EPSG:4326 output still works)"),
    }
    out
}

fn format_dates_point_text(r: &DatesPointOutput) -> String {
    let p = &r.point;
    let mut out = format!(
        "Historical Imagery Dates at ({:.6}, {:.6}) z={}..={}\n",
        p.lon, p.lat, p.min_zoom, p.max_zoom
    );
    out.push_str(&format!("  Unique dates ({}): ", p.all_dates.len()));
    if p.all_dates.is_empty() {
        out.push_str("(none)\n");
    } else {
        out.push_str(&p.all_dates.join(", "));
        out.push('\n');
    }
    for zinfo in &p.per_zoom {
        let fb = if zinfo.is_fallback { " [fallback]" } else { "" };
        out.push_str(&format!(
            "  z={:<2} tile={}{}: {} dates\n",
            zinfo.zoom,
            zinfo.tile_path,
            fb,
            zinfo.dates.len()
        ));
    }
    if let Some(ref path) = r.geojson_path {
        out.push_str(&format!("  GeoJSON: {}\n", path.display()));
    }
    out.trim_end().to_owned()
}

fn format_dates_aoi_text(r: &DatesAoiOutput) -> String {
    let a = &r.availability;
    let mut out = format!(
        "Historical Imagery Availability (z={}, tiles={}/{}, bbox={:.5},{:.5},{:.5},{:.5})\n",
        a.zoom,
        a.tiles_with_data,
        a.total_tiles,
        a.bounds.west,
        a.bounds.south,
        a.bounds.east,
        a.bounds.north
    );
    if a.dates.is_empty() {
        out.push_str("  No imagery dates matched filters.\n");
    } else {
        out.push_str("  Date        Tiles   Coverage\n");
        for d in &a.dates {
            out.push_str(&format!(
                "  {}  {:>5}   {:>6.1}%\n",
                d.date,
                d.tile_count,
                d.coverage_ratio * 100.0
            ));
        }
    }
    if let Some(ref path) = r.geojson_path {
        out.push_str(&format!("  GeoJSON: {}\n", path.display()));
    }
    out.trim_end().to_owned()
}

fn format_plan_text(p: &DownloadPlan) -> String {
    let mut out = format!(
        "Download Plan (z={}, date={}, match={:?})\n",
        p.zoom,
        p.target_date.as_deref().unwrap_or("latest"),
        p.match_policy
    );
    out.push_str(&format!(
        "  Tiles: total={}, resolved={}, missing={}, cached={}, network={}\n",
        p.total_tiles, p.resolved_tiles, p.missing_tiles, p.cached_tiles, p.network_tiles
    ));
    out.push_str(&format!(
        "  URL dedup: unique_urls={}, saved={}\n",
        p.unique_urls, p.dedup_saved
    ));
    out.push_str(&format!(
        "  Date fidelity: exact_ratio={:.1}%, fallback_zoom_tiles={}, actual_dates=[{}]\n",
        p.exact_date_ratio * 100.0,
        p.fallback_zoom_tiles,
        p.actual_dates.join(", ")
    ));
    out.push_str(&format!(
        "  Raster: {}x{} px (pixel_size={:.8} deg), est_download={}\n",
        p.raster_width,
        p.raster_height,
        p.pixel_size,
        format_bytes(p.estimated_bytes)
    ));
    if p.budget_exceeded {
        out.push_str(&format!(
            "  Budget: EXCEEDED (max_tiles={:?}, recommended_zoom={:?})\n",
            p.max_tiles, p.recommended_zoom
        ));
    }
    out.trim_end().to_owned()
}

fn format_dates_wayback_text(r: &DatesWaybackOutput) -> String {
    let mut out = format!("Esri Wayback Imagery Dates (z={})\n", r.zoom);
    out.push_str(&format!("  Unique dates ({}): ", r.all_dates.len()));
    if r.all_dates.is_empty() {
        out.push_str("(none)\n");
    } else {
        out.push_str(&r.all_dates.join(", "));
        out.push('\n');
    }
    for d in &r.dates {
        out.push_str(&format!(
            "  {}  release={:<6}  cov={:>5.1}%  {}\n",
            d.release_date.to_iso(),
            d.release_num,
            d.coverage_ratio * 100.0,
            d.item_title
        ));
    }
    for rel in &r.releases {
        out.push_str(&format!(
            "  {}  release={:<6}  {}\n",
            rel.release_date.to_iso(),
            rel.release_num,
            rel.item_title
        ));
    }
    if let Some(ref path) = r.geojson_path {
        out.push_str(&format!("  GeoJSON: {}\n", path.display()));
    }
    out.trim_end().to_owned()
}

fn format_dates_unified_text(r: &DatesUnifiedOutput) -> String {
    let mut out = format!(
        "Unified Historical Imagery Dates (source={}, total_records={}, unique_dates={})\n",
        r.source,
        r.records.len(),
        r.all_dates.len()
    );
    for rec in &r.records {
        let cov = rec
            .coverage_ratio
            .map(|c| format!("{:>5.1}%", c * 100.0))
            .unwrap_or_else(|| "  n/a".to_owned());
        out.push_str(&format!(
            "  {:<12}  {}  cov={}\n",
            rec.source, rec.date, cov
        ));
    }
    if let Some(ref path) = r.geojson_path {
        out.push_str(&format!("  GeoJSON: {}\n", path.display()));
    }
    out.trim_end().to_owned()
}

fn format_catalog_text(r: &CatalogOutput) -> String {
    let mut out = format!(
        "Catalog (source={}, z={}, features={}, records={}, unique_tiles={})\n",
        r.source, r.zoom, r.features_count, r.records_count, r.total_tiles_unique
    );
    for f in &r.features {
        out.push_str(&format!(
            "  - {}: tiles={}, dates={}, best_cov={:.1}%\n",
            f.feature_id,
            f.total_tiles,
            f.dates_available,
            f.best_coverage_ratio * 100.0
        ));
    }
    if let Some(ref csv) = r.csv_path {
        out.push_str(&format!("  Catalog CSV: {}\n", csv.display()));
    }
    if let Some(ref mat) = r.matrix_path {
        out.push_str(&format!("  Coverage Matrix CSV: {}\n", mat.display()));
    }
    out.trim_end().to_owned()
}

fn format_plan_wayback_text(p: &PlanWaybackOutput) -> String {
    let mut out = format!(
        "Wayback Download Plan (z={}, target={}, matched={} #{})\n",
        p.zoom,
        p.target_date.as_deref().unwrap_or("latest"),
        p.matched_release_date,
        p.matched_release_num
    );
    out.push_str(&format!("  Release: {}\n", p.matched_item_title));
    out.push_str(&format!(
        "  Tiles: total={}, est_download={}\n",
        p.total_tiles,
        format_bytes(p.estimated_bytes)
    ));
    out.push_str(&format!(
        "  Raster: {}x{} px ({})\n",
        p.raster_width, p.raster_height, p.crs
    ));
    out.trim_end().to_owned()
}

fn format_download_text(out_rep: &DownloadSingleOutput) -> String {
    let r = &out_rep.report;
    let mut out = format!("Downloaded GeoTIFF: {}\n", r.out_path.display());
    out.push_str(&format!(
        "  Raster: {}x{}x{} ({}), size={}\n",
        r.width,
        r.height,
        r.bands,
        r.crs,
        format_bytes(r.bytes_written)
    ));
    out.push_str(&format!(
        "  Tiles: total={}, resolved={}, http={}, cached={}, missing={}, fallback_zoom={}\n",
        r.total_tiles,
        r.resolved_tiles,
        r.downloaded_tiles,
        r.cached_tiles,
        r.missing_tiles,
        r.fallback_zoom_tiles
    ));
    out.push_str(&format!(
        "  Dates: exact_ratio={:.1}%, actual=[{}]\n",
        r.exact_date_ratio * 100.0,
        r.actual_dates.join(", ")
    ));
    if let Some(ref wf) = r.world_file_path {
        out.push_str(&format!("  World file: {}\n", wf.display()));
    }
    if let Some(ref png) = r.preview_png_path {
        out.push_str(&format!("  Preview PNG: {}\n", png.display()));
    }
    if let Some(ref prov) = r.provenance_path {
        out.push_str(&format!("  Provenance: {}\n", prov.display()));
    }
    if let Some(ref cog) = out_rep.cog {
        out.push_str(&format!(
            "  COG/Overviews: {:?}, levels={:?}, size={}\n",
            cog.backend,
            cog.overview_levels,
            format_bytes(cog.bytes_written)
        ));
    }
    out.trim_end().to_owned()
}

fn format_download_wayback_text(out_rep: &DownloadWaybackOutput) -> String {
    let r = &out_rep.report;
    let mut out = format!("Downloaded Wayback GeoTIFF: {}\n", r.path.display());
    out.push_str(&format!(
        "  Release: #{} ({}) {}\n",
        r.release_num,
        r.release_date.to_iso(),
        r.item_title
    ));
    out.push_str(&format!(
        "  Raster: {}x{}x{} ({}), tiles={}, size={}\n",
        r.width,
        r.height,
        r.bands,
        r.crs,
        r.tiles_written,
        format_bytes(r.bytes_written)
    ));
    if let Some(ref cog) = out_rep.cog {
        out.push_str(&format!(
            "  COG/Overviews: {:?}, levels={:?}, size={}\n",
            cog.backend,
            cog.overview_levels,
            format_bytes(cog.bytes_written)
        ));
    }
    out.trim_end().to_owned()
}

fn format_download_gpkg_text(r: &DownloadGpkgOutput) -> String {
    let mut out = format!(
        "Packed GeoPackage ({}): {}\n",
        r.source,
        r.report.path.display()
    );
    out.push_str(&format!(
        "  Layers: {}, Total tiles: {}, Size: {}\n",
        r.report.layers.len(),
        r.report.total_tiles,
        format_bytes(r.report.bytes_written)
    ));
    for l in &r.report.layers {
        out.push_str(&format!(
            "    - {} (EPSG:{}, z={}, tiles={})\n",
            l.table_name, l.srs_id, l.zoom, l.tiles_written
        ));
    }
    out.trim_end().to_owned()
}

fn format_download_mbtiles_text(r: &DownloadMbtilesOutput) -> String {
    format!(
        "Packed MBTiles ({}): {}\n  Format: {}, Zoom: {}..={}, Tiles: {}, Size: {}",
        r.source,
        r.report.path.display(),
        r.report.format,
        r.report.minzoom,
        r.report.maxzoom,
        r.report.total_tiles,
        format_bytes(r.report.bytes_written)
    )
}

fn format_multi_text(label: &str, m: &MultiDownloadOutput) -> String {
    let mut out = format!(
        "{label} complete: {}/{} succeeded ({} failed)\n",
        m.succeeded, m.total, m.failed
    );
    if let Some(ref jd) = m.job_dir {
        out.push_str(&format!("  Job dir: {}\n", jd.display()));
    }
    for item in &m.results {
        if let Some(ref rep) = item.report {
            out.push_str(&format!(
                "  [OK]   {} -> {} ({}x{}, {}, dates={})\n",
                item.id,
                item.out_path.display(),
                rep.width,
                rep.height,
                format_bytes(rep.bytes_written),
                rep.actual_dates.join(",")
            ));
        } else if let Some(ref wrep) = item.wayback_report {
            out.push_str(&format!(
                "  [OK]   {} -> {} ({}x{}, {}, wayback={})\n",
                item.id,
                item.out_path.display(),
                wrep.width,
                wrep.height,
                format_bytes(wrep.bytes_written),
                wrep.release_date.to_iso()
            ));
        } else if let Some(ref grep) = item.gpkg_report {
            out.push_str(&format!(
                "  [OK]   {} -> {} (gpkg layers={}, tiles={}, {})\n",
                item.id,
                item.out_path.display(),
                grep.layers.len(),
                grep.total_tiles,
                format_bytes(grep.bytes_written)
            ));
        } else if let Some(ref mrep) = item.mbtiles_report {
            out.push_str(&format!(
                "  [OK]   {} -> {} (mbtiles tiles={}, {})\n",
                item.id,
                item.out_path.display(),
                mrep.total_tiles,
                format_bytes(mrep.bytes_written)
            ));
        } else if let Some(ref err) = item.error {
            out.push_str(&format!(
                "  [FAIL] {} -> {} ({}: {})\n",
                item.id,
                item.out_path.display(),
                err.code,
                err.message
            ));
        } else {
            out.push_str(&format!(
                "  [SKIP] {} -> {} (already completed)\n",
                item.id,
                item.out_path.display()
            ));
        }
    }
    out.trim_end().to_owned()
}

fn format_dump_text(r: &DumpReport) -> String {
    let mut out = format!("Dumped tiles to: {}\n", r.out_dir.display());
    out.push_str(&format!(
        "  Tiles: total={}, written={}, cached={}, missing={}, size={}\n",
        r.total_tiles,
        r.written_tiles,
        r.cached_tiles,
        r.missing_tiles,
        format_bytes(r.bytes_written)
    ));
    if let Some(ref m) = r.manifest_path {
        out.push_str(&format!("  Manifest: {}\n", m.display()));
    }
    out.trim_end().to_owned()
}

fn format_cache_stats_text(s: &CacheStats) -> String {
    let mut out = format!("Cache Stats (mode={:?}, dir={})\n", s.mode, s.dir.display());
    out.push_str(&format!(
        "  L1 memory: packets={} ({}), tiles={} ({}), negative={}, hits={}, misses={}\n",
        s.l1.packet_entries,
        format_bytes(s.l1.packet_bytes),
        s.l1.tile_entries,
        format_bytes(s.l1.tile_bytes),
        s.l1.negative_entries,
        s.l1.hits,
        s.l1.misses
    ));
    match &s.l2_meta {
        Some(m) => out.push_str(&format!(
            "  L2 meta.sqlite: entries={}, payload={}, file={}, lock_errors={}\n",
            m.entries,
            format_bytes(m.total_bytes),
            format_bytes(m.file_bytes),
            m.lock_errors
        )),
        None => out.push_str("  L2 meta.sqlite: disabled\n"),
    }
    match &s.l3_tiles {
        Some(t) => out.push_str(&format!(
            "  L3 tiles.sqlite: entries={}, payload={}, file={}, lock_errors={}\n",
            t.entries,
            format_bytes(t.total_bytes),
            format_bytes(t.file_bytes),
            t.lock_errors
        )),
        None => out.push_str("  L3 tiles.sqlite: disabled\n"),
    }
    out.trim_end().to_owned()
}

fn format_cache_prune_text(p: &PruneReport) -> String {
    format!(
        "Cache Prune: deleted_rows={}, reclaimed={}, remaining={}",
        p.deleted_rows,
        format_bytes(p.reclaimed_bytes),
        format_bytes(p.remaining_bytes)
    )
}

fn format_cache_clear_text(c: &CacheClearOutput) -> String {
    format!(
        "Cache Clear: scope={}, cleared={}, dir={}",
        c.scope,
        c.cleared,
        c.dir.display()
    )
}
