use crate::commands::args::BatchArgs;
use crate::commands::helpers::{
    parse_compression_str, parse_target_date, read_single_aoi, resolve_compression,
    validate_fallback,
};
use gehi_core::{
    Aoi, BBox, BatchDownloadTask, BigTiffMode, DateMatchPolicy, DownloadOptions,
    FeatureSelectionRule, GehiError, ImagerySource, MAX_LEVEL, ResampleMode, Result, SelectionRule,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum BboxInput {
    Str(String),
    Arr([f64; 4]),
}

#[derive(Debug, Deserialize)]
struct BatchTaskSpec {
    id: Option<String>,
    source: Option<String>,
    bbox: Option<BboxInput>,
    aoi: Option<PathBuf>,
    wkt: Option<String>,
    zoom: u8,
    date: Option<String>,
    #[serde(rename = "match", alias = "match_policy")]
    match_policy: Option<String>,
    max_date_diff_days: Option<u32>,
    fallback_levels: Option<u8>,
    output: PathBuf,
    compression: Option<String>,
    jpeg_quality: Option<u8>,
    alpha: Option<bool>,
    clip_aoi: Option<bool>,
    crs: Option<String>,
    max_tiles: Option<usize>,
    max_raster_mb: Option<u64>,
    preview_png: Option<PathBuf>,
    preview_max_edge: Option<u32>,
    provenance: Option<bool>,
    world_file: Option<bool>,
    resample: Option<String>,
    overwrite: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RulesFileDoc {
    FeatureRules(Vec<FeatureSelectionRule>),
    GlobalRules(Vec<SelectionRule>),
    Wrapped {
        zoom: Option<u8>,
        rules: Vec<FeatureSelectionRule>,
    },
}

pub(super) fn detect_is_catalog_csv(path: &Path) -> Result<bool> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
    {
        return Ok(true);
    }
    let raw = std::fs::read_to_string(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read batch manifest '{}': {e}",
            path.display()
        ))
    })?;
    let first_non_empty = raw.lines().map(str::trim).find(|l| !l.is_empty());
    Ok(first_non_empty.is_some_and(|l| !l.starts_with('{') && l.contains("feature_id")))
}

pub(super) fn parse_rules_file(path: &Path) -> Result<(Vec<FeatureSelectionRule>, Option<u8>)> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read selection rules file '{}': {e}",
            path.display()
        ))
    })?;
    let doc: RulesFileDoc = serde_json::from_str(&raw).map_err(|e| {
        GehiError::invalid_input(format!(
            "Invalid selection rules JSON in '{}': {e}",
            path.display()
        ))
    })?;
    match doc {
        RulesFileDoc::FeatureRules(rules) => Ok((rules, None)),
        RulesFileDoc::GlobalRules(rules) => Ok((
            rules
                .into_iter()
                .map(FeatureSelectionRule::global)
                .collect(),
            None,
        )),
        RulesFileDoc::Wrapped { zoom, rules } => Ok((rules, zoom)),
    }
}

pub(super) fn parse_jsonl_tasks(path: &Path, args: &BatchArgs) -> Result<Vec<BatchDownloadTask>> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to read batch tasks file '{}': {e}",
            path.display()
        ))
    })?;

    let mut tasks = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let spec: BatchTaskSpec = serde_json::from_str(trimmed).map_err(|e| {
            GehiError::invalid_input(format!(
                "Invalid JSON on line {line_no} of '{}': {e}",
                path.display()
            ))
        })?;

        let aoi_count = usize::from(spec.bbox.is_some())
            + usize::from(spec.aoi.is_some())
            + usize::from(spec.wkt.is_some());
        if aoi_count != 1 {
            return Err(GehiError::invalid_input(format!(
                "Batch task on line {line_no} must specify exactly one of bbox, aoi, or wkt"
            )));
        }
        let aoi = match (&spec.bbox, &spec.aoi, &spec.wkt) {
            (Some(BboxInput::Str(s)), _, _) => Aoi::from_bbox(BBox::parse_str(s)?),
            (Some(BboxInput::Arr([w, s, e, n])), _, _) => {
                Aoi::from_bbox(BBox::new(*w, *s, *e, *n)?)
            }
            (_, Some(p), _) => read_single_aoi(p, args.id_field.as_deref())?,
            (_, _, Some(wkt)) => Aoi::from_wkt_str(wkt)?,
            _ => unreachable!(),
        };

        if spec.zoom > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "Batch task line {line_no}: zoom {} exceeds MAX_LEVEL ({MAX_LEVEL})",
                spec.zoom
            )));
        }

        let fallback_levels = spec.fallback_levels.unwrap_or(0);
        validate_fallback(fallback_levels)?;

        let target_date = parse_target_date(spec.date.as_deref().unwrap_or("latest"))?;
        let match_policy =
            DateMatchPolicy::parse_str(spec.match_policy.as_deref().unwrap_or("on_or_before"))?;
        let (compression, jpeg_passthrough) = match spec.compression.as_deref() {
            Some(s) => parse_compression_str(s, spec.jpeg_quality.unwrap_or(args.jpeg_quality))?,
            None => resolve_compression(
                args.compression,
                spec.jpeg_quality.unwrap_or(args.jpeg_quality),
            )?,
        };
        let resample_mode = match spec
            .resample
            .as_deref()
            .unwrap_or("nearest")
            .to_ascii_lowercase()
            .as_str()
        {
            "nearest" => ResampleMode::Nearest,
            "bilinear" => ResampleMode::Bilinear,
            other => {
                return Err(GehiError::invalid_input(format!(
                    "Batch task line {line_no}: unknown resample mode '{other}' (expected nearest or bilinear)"
                )));
            }
        };

        let overwrite = spec.overwrite.unwrap_or(args.overwrite);
        let effective_max_tiles = spec.max_tiles.unwrap_or(args.max_tiles);
        let max_raster_bytes = spec
            .max_raster_mb
            .or(args.max_raster_mb)
            .map(|mb| mb.saturating_mul(1024 * 1024));

        let opts = DownloadOptions {
            target_date,
            match_policy,
            max_date_diff_days: spec.max_date_diff_days,
            fallback_levels,
            resample_mode,
            compression,
            jpeg_passthrough,
            alpha: spec.alpha.unwrap_or(args.alpha),
            clip_to_aoi: spec.clip_aoi.unwrap_or(args.clip_aoi),
            bigtiff: BigTiffMode::Auto,
            world_file: spec.world_file.unwrap_or(args.world_file),
            preview_png: spec.preview_png,
            preview_max_edge: spec.preview_max_edge.unwrap_or(1024).max(1),
            write_provenance: spec.provenance.unwrap_or(args.provenance),
            provenance_path: None,
            target_crs: spec.crs.or_else(|| args.crs.clone()),
            max_tiles: (effective_max_tiles > 0).then_some(effective_max_tiles),
            force_no_limit: effective_max_tiles == 0,
            overwrite,
            max_raster_bytes,
        };

        let task_source = match spec
            .source
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("wayback" | "esri" | "esri_wayback") => ImagerySource::EsriWayback,
            Some("google" | "google_earth") => ImagerySource::GoogleEarth,
            Some(other) => {
                return Err(GehiError::invalid_input(format!(
                    "Invalid source '{other}' at line {line_no} in '{}'; expected 'google' or 'wayback'",
                    path.display()
                )));
            }
            None => match args.source {
                crate::commands::args::CliSource::Wayback => ImagerySource::EsriWayback,
                _ => ImagerySource::GoogleEarth,
            },
        };

        tasks.push(BatchDownloadTask {
            id: spec.id.unwrap_or_else(|| format!("task-{line_no}")),
            aoi,
            zoom: spec.zoom,
            out_path: spec.output,
            options: opts,
            source: task_source,
        });
    }

    Ok(tasks)
}
