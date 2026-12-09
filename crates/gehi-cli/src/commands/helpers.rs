use crate::commands::CommandExecution;
use crate::commands::args::{AoiArgs, CliCompression, GlobalArgs};
use crate::output::{CliBatchTaskResult, ErrorEnvelope, MultiDownloadOutput};
use gehi_core::export::{
    CogOptions, CogReport, GpkgRasterWriter, GpkgTileCrs, GpkgWriteReport, MbtilesOptions,
    MbtilesWriteReport, MbtilesWriter, build_cog_or_overviews, keyhole_row_to_gpkg_row,
};
use gehi_core::provider::{WAYBACK_MAX_ZOOM, WaybackClient, WaybackRelease, aoi_to_xyz_tiles};
use gehi_core::vector::{parse_wkt_features, read_features};
use gehi_core::{
    Aoi, BBox, CacheConfig, CacheManager, CacheMode, Compression, DateMatchPolicy, DownloadOptions,
    EgressConfig, EgressPool, EgressPoolConfig, EngineConfig, FeatureSpec, GehiEngine, GehiError,
    KeyholeTile, PackedDate, ResolveOptions, Result,
};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;

pub fn fail_early(err: GehiError, warnings: &mut Vec<String>) -> CommandExecution {
    CommandExecution {
        result: Err(err),
        warnings: std::mem::take(warnings),
        metrics: None,
    }
}

pub fn build_engine_config(
    global: &GlobalArgs,
    warnings: &mut Vec<String>,
    cache_mode_override: Option<CacheMode>,
    max_raster_mb: Option<u64>,
) -> Result<EngineConfig> {
    if global.connections == 0 {
        return Err(GehiError::invalid_input("--connections must be >= 1"));
    }
    if global.connections > 16 {
        warnings.push(format!(
            "--connections {} exceeds engine max 16; clamping to 16",
            global.connections
        ));
    }
    if global.timeout_secs == 0 {
        return Err(GehiError::invalid_input("--timeout-secs must be >= 1"));
    }
    if !global.max_cache_gb.is_finite() || global.max_cache_gb <= 0.0 {
        return Err(GehiError::invalid_input(format!(
            "--max-cache-gb must be a positive finite number, got {}",
            global.max_cache_gb
        )));
    }

    let default_cache = CacheConfig::default();
    let cache_cfg = CacheConfig {
        mode: cache_mode_override.unwrap_or_else(|| global.cache.into()),
        dir: global.cache_dir.clone().unwrap_or(default_cache.dir),
        max_tile_cache_bytes: (global.max_cache_gb * 1024.0 * 1024.0 * 1024.0).round() as u64,
        ..default_cache
    };
    let mut cfg = EngineConfig {
        cache: cache_cfg,
        timeout_secs: global.timeout_secs,
        disable_system_proxy: global.no_proxy,
        ..EngineConfig::default()
    };

    if let Some(mb) = max_raster_mb {
        if mb == 0 {
            return Err(GehiError::invalid_input("--max-raster-mb must be >= 1"));
        }
        cfg.max_raster_bytes = mb.saturating_mul(1024 * 1024);
    }

    let clean_proxies: Vec<String> = global
        .proxies
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    if global.no_proxy && (!clean_proxies.is_empty() || global.proxy_file.is_some()) {
        warnings.push(
            "--no-proxy set: ignoring configured --proxy / --proxy-file / GEHI_PROXIES entries and using direct connection"
                .to_owned(),
        );
    }

    let mut base_egress = EgressConfig {
        connections: global.connections.clamp(1, 16),
        ..EgressConfig::default()
    };
    if let Some(min_c) = global.min_concurrency {
        if min_c == 0 {
            return Err(GehiError::invalid_input("--min-concurrency must be >= 1"));
        }
        base_egress.min_concurrency = min_c;
    }
    if let Some(max_c) = global.max_concurrency {
        if max_c == 0 {
            return Err(GehiError::invalid_input("--max-concurrency must be >= 1"));
        }
        base_egress.max_concurrency = max_c;
    }
    if base_egress.min_concurrency > base_egress.max_concurrency {
        return Err(GehiError::invalid_input(format!(
            "--min-concurrency ({}) cannot exceed --max-concurrency ({})",
            base_egress.min_concurrency, base_egress.max_concurrency
        )));
    }
    base_egress.initial_concurrency = base_egress
        .initial_concurrency
        .clamp(base_egress.min_concurrency, base_egress.max_concurrency);

    if global.no_proxy {
        cfg.egresses = vec![base_egress];
        return Ok(cfg);
    }

    let mut pool_egresses: Vec<EgressConfig> = Vec::new();
    let mut include_direct = global.include_direct;

    if let Some(ref proxy_file) = global.proxy_file {
        let pool_cfg = EgressPoolConfig::from_proxy_file(proxy_file)?;
        include_direct |= pool_cfg.include_direct;
        for mut eg in pool_cfg.egresses {
            eg.connections = eg.connections.clamp(1, 16);
            if let Some(min_c) = global.min_concurrency {
                eg.min_concurrency = min_c;
            }
            if let Some(max_c) = global.max_concurrency {
                eg.max_concurrency = max_c;
            }
            if eg.min_concurrency > eg.max_concurrency {
                return Err(GehiError::invalid_input(format!(
                    "Egress '{}' min_concurrency ({}) exceeds max_concurrency ({})",
                    eg.name, eg.min_concurrency, eg.max_concurrency
                )));
            }
            eg.initial_concurrency = eg
                .initial_concurrency
                .clamp(eg.min_concurrency, eg.max_concurrency);
            pool_egresses.push(eg);
        }
    }

    let existing_proxy_count = pool_egresses.len();
    for (idx, url) in clean_proxies.into_iter().enumerate() {
        if url.eq_ignore_ascii_case("direct") {
            include_direct = true;
            continue;
        }
        let mut eg = base_egress.clone();
        eg.name = format!("proxy-{}", existing_proxy_count + idx + 1);
        eg.proxy_url = Some(url);
        pool_egresses.push(eg);
    }

    if pool_egresses.is_empty() {
        cfg.egresses = vec![base_egress];
    } else {
        let pool_cfg = EgressPoolConfig {
            egresses: pool_egresses,
            include_direct,
        };
        let mut resolved = pool_cfg.into_egresses();
        if include_direct
            && let Some(first) = resolved.first_mut()
            && first.proxy_url.is_none()
            && first.name == "direct"
        {
            *first = base_egress;
        }
        cfg.egresses = resolved;
    }

    Ok(cfg)
}

pub fn build_wayback_client(cfg: &EngineConfig) -> Result<WaybackClient> {
    let egresses = if cfg.egresses.is_empty() {
        vec![EgressConfig::default()]
    } else {
        cfg.egresses.clone()
    };
    let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
    let disable_system_proxy = cfg.disable_system_proxy || cfg.base_url_override.is_some();
    let egress = if cfg.allow_custom_hosts || disable_system_proxy || cfg.aimd_overrides.is_some() {
        EgressPool::with_options(
            egresses,
            timeout,
            cfg.max_retries,
            cfg.allow_custom_hosts,
            disable_system_proxy,
            cfg.aimd_overrides.clone(),
        )?
    } else {
        EgressPool::new(egresses, timeout, cfg.max_retries)?
    };
    let cache = CacheManager::new(cfg.cache.clone())?;
    Ok(WaybackClient::new(Arc::new(egress), Arc::new(cache)))
}

/// Reads a single `Aoi` from any supported vector file (`.geojson`, `.shp`, `.gpkg`, `.kml`, `.kmz`, `.wkt`).
pub fn read_single_aoi(path: &Path, id_field: Option<&str>) -> Result<Aoi> {
    let features = read_features(path, id_field)?;
    if features.len() == 1 {
        return Ok(features.into_iter().next().expect("len == 1").aoi);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    if matches!(ext.as_deref(), Some("geojson" | "json" | "wkt")) {
        return Aoi::from_file(path);
    }
    // Union bounding box for multi-feature binary/XML vector files when a single AOI is requested.
    let mut west = f64::INFINITY;
    let mut south = f64::INFINITY;
    let mut east = f64::NEG_INFINITY;
    let mut north = f64::NEG_INFINITY;
    for feat in &features {
        let b = feat.aoi.bounds();
        west = west.min(b.west);
        south = south.min(b.south);
        east = east.max(b.east);
        north = north.max(b.north);
    }
    Ok(Aoi::from_bbox(BBox::new(west, south, east, north)?))
}

/// Parses `AoiArgs` into a single `Aoi`.
pub fn parse_aoi_args(args: &AoiArgs) -> Result<Aoi> {
    let count = usize::from(args.bbox.is_some())
        + usize::from(args.aoi.is_some())
        + usize::from(args.wkt.is_some());
    if count == 0 {
        return Err(GehiError::invalid_input(
            "One of --bbox, --aoi, or --wkt is required",
        ));
    }
    if count > 1 {
        return Err(GehiError::invalid_input(
            "Specify exactly one of --bbox, --aoi, or --wkt",
        ));
    }
    if let Some(ref b) = args.bbox {
        return Ok(Aoi::from_bbox(BBox::parse_str(b)?));
    }
    if let Some(ref path) = args.aoi {
        return read_single_aoi(path, args.id_field.as_deref());
    }
    if let Some(ref wkt) = args.wkt {
        return Aoi::from_wkt_str(wkt);
    }
    unreachable!("count == 1 guaranteed")
}

/// Parses `AoiArgs` into a list of named `FeatureSpec`s for multi-feature catalog/batch workflows.
pub fn parse_feature_specs(args: &AoiArgs) -> Result<Vec<FeatureSpec>> {
    let count = usize::from(args.bbox.is_some())
        + usize::from(args.aoi.is_some())
        + usize::from(args.wkt.is_some());
    if count == 0 {
        return Err(GehiError::invalid_input(
            "One of --bbox, --aoi, or --wkt is required",
        ));
    }
    if count > 1 {
        return Err(GehiError::invalid_input(
            "Specify exactly one of --bbox, --aoi, or --wkt",
        ));
    }
    if let Some(ref b) = args.bbox {
        return Ok(vec![FeatureSpec::new(
            "aoi",
            Aoi::from_bbox(BBox::parse_str(b)?),
        )]);
    }
    if let Some(ref path) = args.aoi {
        let vf = read_features(path, args.id_field.as_deref())?;
        return Ok(vf
            .into_iter()
            .map(|f| FeatureSpec {
                id: f.id,
                aoi: f.aoi,
                properties: f.properties,
            })
            .collect());
    }
    if let Some(ref wkt) = args.wkt {
        let vf = parse_wkt_features(wkt, args.id_field.as_deref())?;
        return Ok(vf
            .into_iter()
            .map(|f| FeatureSpec {
                id: f.id,
                aoi: f.aoi,
                properties: f.properties,
            })
            .collect());
    }
    unreachable!("count == 1 guaranteed")
}

pub fn validate_fallback(fallback_levels: u8) -> Result<()> {
    if fallback_levels > 8 {
        return Err(GehiError::invalid_input(format!(
            "--fallback-levels ({fallback_levels}) cannot exceed 8"
        )));
    }
    Ok(())
}

pub fn parse_point(s: &str) -> Result<(f64, f64)> {
    let parts: Vec<&str> = s.split(',').map(str::trim).collect();
    if parts.len() != 2 {
        return Err(GehiError::invalid_input(format!(
            "Invalid --point '{s}': expected 'lon,lat' (two comma-separated floats)"
        ))
        .with_hint("Provide longitude first, then latitude, e.g. --point 116.391,39.907"));
    }
    let lon = parts[0].parse::<f64>().map_err(|_| {
        GehiError::invalid_input(format!("Invalid longitude in --point: '{}'", parts[0]))
    })?;
    let lat = parts[1].parse::<f64>().map_err(|_| {
        GehiError::invalid_input(format!("Invalid latitude in --point: '{}'", parts[1]))
    })?;
    let _ = KeyholeTile::lon_lat_to_row_col(lon, lat, 0)?;
    Ok((lon, lat))
}

pub fn parse_target_date(raw: &str) -> Result<Option<PackedDate>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
        Ok(None)
    } else {
        Ok(Some(PackedDate::parse_iso(trimmed)?))
    }
}

pub fn parse_date_list(raw: &str) -> Result<Vec<(String, Option<PackedDate>)>> {
    let tokens: Vec<&str> = raw.split(',').map(str::trim).collect();
    if tokens.is_empty() || tokens.iter().any(|t| t.is_empty()) {
        return Err(GehiError::invalid_input(format!(
            "Invalid --date specification '{raw}': expected YYYY-MM-DD, latest, or comma-separated dates"
        )));
    }
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if tok.eq_ignore_ascii_case("latest") {
            out.push(("latest".to_owned(), None));
        } else {
            let pd = PackedDate::parse_iso(tok)?;
            out.push((pd.to_iso(), Some(pd)));
        }
    }
    Ok(out)
}

pub fn resolve_compression(c: CliCompression, jpeg_quality: u8) -> Result<(Compression, bool)> {
    if !(1..=100).contains(&jpeg_quality) {
        return Err(GehiError::invalid_input(format!(
            "--jpeg-quality must be in 1..=100, got {jpeg_quality}"
        )));
    }
    Ok(match c {
        CliCompression::Deflate => (Compression::Deflate, false),
        CliCompression::Zstd => (Compression::Zstd, false),
        CliCompression::Lzw => (Compression::Lzw, false),
        CliCompression::Jpeg => (
            Compression::Jpeg {
                quality: jpeg_quality,
            },
            false,
        ),
        CliCompression::JpegPassthrough => (Compression::Deflate, true),
        CliCompression::None => (Compression::None, false),
    })
}

pub fn parse_compression_str(s: &str, jpeg_quality: u8) -> Result<(Compression, bool)> {
    let cli_comp = match s.trim().to_ascii_lowercase().as_str() {
        "deflate" => CliCompression::Deflate,
        "zstd" => CliCompression::Zstd,
        "lzw" => CliCompression::Lzw,
        "jpeg" | "jpg" => CliCompression::Jpeg,
        "jpeg-passthrough" | "jpeg_passthrough" => CliCompression::JpegPassthrough,
        "none" => CliCompression::None,
        other => {
            return Err(GehiError::invalid_input(format!(
                "Unknown compression '{other}'; expected one of: deflate, zstd, lzw, jpeg, jpeg-passthrough, none"
            )));
        }
    };
    resolve_compression(cli_comp, jpeg_quality)
}

pub fn enforce_local_tile_budget(aoi: &Aoi, zoom: u8, max_tiles: usize) -> Result<()> {
    if max_tiles == 0 {
        return Ok(());
    }
    let est = aoi.bbox_tile_count(zoom)?;
    let exceed_fast = match aoi {
        Aoi::BBox(_) => est > max_tiles as u64,
        Aoi::Geometry { .. } => est > 500_000 && est > max_tiles as u64,
    };
    if exceed_fast {
        let rec_zoom = compute_recommended_zoom(aoi, zoom, max_tiles);
        return Err(GehiError::budget_exceeded(format!(
            "Requested AOI at zoom {zoom} requires ~{est} tiles, exceeding --max-tiles guardrail ({max_tiles})"
        ))
        .with_hint(format!(
            "Lower zoom to -z {rec_zoom}, shrink the AOI, or raise --max-tiles (0 = unlimited)."
        ))
        .with_details(serde_json::json!({
            "estimated_tiles": est,
            "max_tiles": max_tiles,
            "recommended_zoom": rec_zoom
        })));
    }

    if matches!(aoi, Aoi::Geometry { .. }) {
        let exact = aoi.tiles_for_zoom(zoom)?.len();
        if exact > max_tiles {
            let rec_zoom = compute_recommended_zoom(aoi, zoom, max_tiles);
            return Err(GehiError::budget_exceeded(format!(
                "Requested AOI at zoom {zoom} requires {exact} tiles, exceeding --max-tiles guardrail ({max_tiles})"
            ))
            .with_hint(format!(
                "Lower zoom to -z {rec_zoom}, shrink the AOI, or raise --max-tiles (0 = unlimited)."
            ))
            .with_details(serde_json::json!({
                "estimated_tiles": exact,
                "max_tiles": max_tiles,
                "recommended_zoom": rec_zoom
            })));
        }
    }
    Ok(())
}

pub fn enforce_wayback_tile_budget(aoi: &Aoi, zoom: u8, max_tiles: usize) -> Result<usize> {
    if zoom > WAYBACK_MAX_ZOOM {
        return Err(GehiError::invalid_input(format!(
            "Wayback zoom level {zoom} exceeds maximum supported zoom ({WAYBACK_MAX_ZOOM})"
        )));
    }
    let tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if max_tiles > 0 && tiles.len() > max_tiles {
        let rec_zoom = (0..=zoom)
            .rev()
            .find(|&z| aoi_to_xyz_tiles(aoi, z).is_ok_and(|t| t.len() <= max_tiles))
            .unwrap_or(0);
        return Err(GehiError::budget_exceeded(format!(
            "Requested Wayback AOI at zoom {zoom} requires {} tiles, exceeding --max-tiles guardrail ({max_tiles})",
            tiles.len()
        ))
        .with_hint(format!(
            "Lower zoom to -z {rec_zoom}, shrink the AOI, or raise --max-tiles (0 = unlimited)."
        ))
        .with_details(serde_json::json!({
            "estimated_tiles": tiles.len(),
            "max_tiles": max_tiles,
            "recommended_zoom": rec_zoom
        })));
    }
    Ok(tiles.len())
}

fn compute_recommended_zoom(aoi: &Aoi, current_zoom: u8, max_tiles: usize) -> u8 {
    for z in (0..=current_zoom).rev() {
        if let Ok(count) = aoi.bbox_tile_count(z)
            && count <= max_tiles as u64
        {
            return z;
        }
    }
    0
}

pub fn check_overwrite_safety(path: &Path, overwrite: bool) -> Result<()> {
    if !overwrite && path.exists() {
        return Err(GehiError::io(format!(
            "Refusing to overwrite existing output file '{}'",
            path.display()
        ))
        .with_hint(
            "Pass --overwrite to replace the existing output file, or choose a different --output path.",
        )
        .with_details(serde_json::json!({
            "path": path,
            "overwrite": false
        })));
    }
    Ok(())
}

/// Strictly checks `out_path` AND all enabled sidecars (`.tfw`, `.provenance.json`, `--preview-png`)
/// before touching the network.
pub fn check_download_outputs_overwrite(out_path: &Path, opts: &DownloadOptions) -> Result<()> {
    if opts.overwrite {
        return Ok(());
    }
    let mut targets: Vec<(&str, PathBuf)> = vec![("output file", out_path.to_path_buf())];
    if opts.world_file {
        targets.push(("world file (.tfw)", out_path.with_extension("tfw")));
    }
    if opts.write_provenance || opts.provenance_path.is_some() {
        let prov = opts
            .provenance_path
            .clone()
            .unwrap_or_else(|| out_path.with_extension("provenance.json"));
        targets.push(("provenance JSON sidecar", prov));
    }
    if let Some(ref preview) = opts.preview_png {
        targets.push(("preview PNG sidecar", preview.clone()));
    }

    for (label, path) in targets {
        if path.exists() {
            return Err(GehiError::io(format!(
                "Refusing to overwrite existing {label} '{}'",
                path.display()
            ))
            .with_hint(
                "Pass --overwrite to replace existing output/sidecar files, or choose a different output path.",
            )
            .with_details(serde_json::json!({
                "path": path,
                "kind": label,
                "overwrite": false
            })));
        }
    }
    Ok(())
}

pub fn resolve_single_output_path(output: &Path, date_label: &str, zoom: u8, ext: &str) -> PathBuf {
    if output.is_dir() {
        output.join(format!("{date_label}_z{zoom}.{ext}"))
    } else {
        output.to_path_buf()
    }
}

pub fn has_tiff_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff"))
}

pub fn derive_multi_preview_path(base: &Path, date_label: &str, zoom: u8) -> PathBuf {
    if base
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        let stem = base
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("preview");
        let file_name = format!("{stem}_{date_label}.png");
        match base.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(file_name),
            _ => PathBuf::from(file_name),
        }
    } else {
        base.join(format!("{date_label}_z{zoom}.png"))
    }
}

pub fn summarize_batch_results(
    out_dir: Option<PathBuf>,
    job_dir: Option<PathBuf>,
    failed_tasks_jsonl: Option<PathBuf>,
    failed_tasks_csv: Option<PathBuf>,
    raw: Vec<gehi_core::BatchTaskResult>,
) -> MultiDownloadOutput {
    let total = raw.len();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut results = Vec::with_capacity(total);
    for item in raw {
        let ok = item.error.is_none();
        if ok {
            succeeded += 1;
        } else {
            failed += 1;
        }
        results.push(CliBatchTaskResult {
            id: item.id,
            ok,
            out_path: item.out_path,
            report: item.report,
            wayback_report: None,
            gpkg_report: None,
            mbtiles_report: None,
            cog: None,
            error: item.error.as_ref().map(ErrorEnvelope::from),
        });
    }
    MultiDownloadOutput {
        out_dir,
        job_dir,
        failed_tasks_jsonl,
        failed_tasks_csv,
        total,
        succeeded,
        failed,
        results,
    }
}

pub fn validate_template_safety(template: &str) -> Result<()> {
    let path = Path::new(template);
    for comp in path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(GehiError::invalid_input(format!(
                    "--format-template '{template}' must be a relative path without '..' components"
                )));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(())
}

pub fn date_in_range(date: PackedDate, start: Option<PackedDate>, end: Option<PackedDate>) -> bool {
    if let Some(s) = start
        && date < s
    {
        return false;
    }
    if let Some(e) = end
        && date > e
    {
        return false;
    }
    true
}

/// Atomically writes pretty JSON via `NamedTempFile` + `sync_all` + `persist`.
pub fn write_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            std::fs::create_dir_all(p)?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let payload = serde_json::to_vec_pretty(value)
        .map_err(|e| GehiError::io(format!("Failed to serialize JSON: {e}")))?;
    let mut tmp = NamedTempFile::new_in(&parent)?;
    tmp.write_all(&payload)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| {
        GehiError::io(format!(
            "Failed to atomically persist '{}': {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

pub fn sanitize_gpkg_table_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
        format!("img_{out}")
    } else {
        out
    }
}

pub fn sanitize_filename_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "feature".to_owned()
    } else {
        cleaned
    }
}

pub fn apply_cog_or_overviews(
    tif_path: &Path,
    compression: Compression,
    bigtiff: gehi_core::BigTiffMode,
    want_cog: bool,
    want_overviews: bool,
) -> Result<Option<CogReport>> {
    if !want_cog && !want_overviews {
        return Ok(None);
    }
    let opts = CogOptions {
        compression,
        bigtiff,
        overwrite: true,
        force_pure_rust: !want_cog && want_overviews,
        ..CogOptions::default()
    };
    let report = build_cog_or_overviews(tif_path, tif_path, &opts)?;
    Ok(Some(report))
}

/// Selects the best matching `WaybackRelease` according to `target_date`, `policy`, and `max_date_diff_days`.
pub fn select_wayback_release(
    releases: &[WaybackRelease],
    target_date: Option<PackedDate>,
    policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
) -> Result<&WaybackRelease> {
    if releases.is_empty() {
        return Err(GehiError::no_data("No Esri Wayback releases available"));
    }
    let Some(target) = target_date else {
        return Ok(&releases[0]);
    };

    let days_diff = |a: PackedDate, b: PackedDate| -> i64 {
        let to_days = |d: PackedDate| -> i64 {
            // Simple proleptic day count using chrono-compatible formula via year/month/day
            let y = i64::from(d.year());
            let m = i64::from(d.month());
            let day = i64::from(d.day());
            let (y_adj, m_adj) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
            let era = y_adj.div_euclid(400);
            let yoe = y_adj - era * 400;
            let doy = (153 * m_adj + 2) / 5 + day - 1;
            let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
            era * 146097 + doe
        };
        to_days(a) - to_days(b)
    };

    let within_diff = |d: PackedDate| -> bool {
        match max_date_diff_days {
            Some(max_d) => days_diff(d, target).unsigned_abs() <= u64::from(max_d),
            None => true,
        }
    };

    let matched = match policy {
        DateMatchPolicy::Exact => releases.iter().find(|r| r.release_date == target),
        DateMatchPolicy::OnOrBefore => releases
            .iter()
            .filter(|r| r.release_date <= target && within_diff(r.release_date))
            .max_by(|a, b| {
                a.release_date
                    .cmp(&b.release_date)
                    .then_with(|| a.release_num.cmp(&b.release_num))
            }),
        DateMatchPolicy::OnOrAfter => releases
            .iter()
            .filter(|r| r.release_date >= target && within_diff(r.release_date))
            .min_by(|a, b| {
                a.release_date
                    .cmp(&b.release_date)
                    .then_with(|| a.release_num.cmp(&b.release_num))
            }),
        DateMatchPolicy::Closest => releases
            .iter()
            .filter(|r| within_diff(r.release_date))
            .min_by(|a, b| {
                let da = days_diff(a.release_date, target).unsigned_abs();
                let db = days_diff(b.release_date, target).unsigned_abs();
                da.cmp(&db)
                    .then_with(|| b.release_date.cmp(&a.release_date))
                    .then_with(|| b.release_num.cmp(&a.release_num))
            }),
    };

    matched.ok_or_else(|| {
        GehiError::no_data(format!(
            "No Esri Wayback release matched date {} with policy {:?}",
            target.to_iso(),
            policy
        ))
    })
}

/// Packs one or more Google Earth dated layers into a single lossless GeoPackage.
#[allow(clippy::too_many_arguments)]
pub async fn pack_google_gpkg(
    engine: &GehiEngine,
    aoi: &Aoi,
    zoom: u8,
    date_specs: &[(String, Option<PackedDate>)],
    match_policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
    fallback_levels: u8,
    max_tiles: Option<usize>,
    out_path: &Path,
    overwrite: bool,
) -> Result<GpkgWriteReport> {
    let mut writer = GpkgRasterWriter::create(out_path, overwrite)?;
    for (label, target_date) in date_specs {
        let resolve_opts = ResolveOptions {
            target_date: *target_date,
            match_policy,
            max_date_diff_days,
            fallback_levels,
            max_tiles,
        };
        let plans = engine.resolve_tiles(aoi, zoom, &resolve_opts).await?;
        let fetched = engine.fetch_tiles(&plans, false).await?;

        let mut owned: Vec<(u32, u32, Vec<u8>)> = Vec::new();
        for item in fetched {
            if let Some(bytes) = item.jpeg_bytes {
                let row = keyhole_row_to_gpkg_row(zoom, item.plan.target_tile.row)?;
                owned.push((item.plan.target_tile.col, row, bytes));
            }
        }
        if owned.is_empty() {
            return Err(GehiError::no_data(format!(
                "No Google Earth tiles available for date '{label}' at zoom {zoom}"
            )));
        }
        let refs: Vec<(u32, u32, &[u8])> = owned
            .iter()
            .map(|(c, r, b)| (*c, *r, b.as_slice()))
            .collect();
        let table = sanitize_gpkg_table_name(&format!("ge_{label}_z{zoom}"));
        writer.add_layer(&table, GpkgTileCrs::Epsg4326Keyhole, zoom, &refs)?;
    }
    writer.finish()
}

/// Packs one or more Esri Wayback releases into a single lossless GeoPackage.
pub async fn pack_wayback_gpkg(
    client: &WaybackClient,
    aoi: &Aoi,
    zoom: u8,
    releases: &[&WaybackRelease],
    out_path: &Path,
    overwrite: bool,
) -> Result<GpkgWriteReport> {
    let tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if tiles.is_empty() {
        return Err(GehiError::no_data(format!(
            "AOI produced zero Wayback tiles at zoom {zoom}"
        )));
    }
    let mut writer = GpkgRasterWriter::create(out_path, overwrite)?;
    for rel in releases {
        let mut owned: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(tiles.len());
        for &tile in &tiles {
            if let Ok(bytes) = client.fetch_tile_jpeg(rel, tile).await {
                owned.push((tile.x, tile.y, bytes));
            }
        }
        if owned.is_empty() {
            return Err(GehiError::no_data(format!(
                "No Wayback tiles fetched for release {} ({})",
                rel.release_num,
                rel.release_date.to_iso()
            )));
        }
        let refs: Vec<(u32, u32, &[u8])> = owned
            .iter()
            .map(|(c, r, b)| (*c, *r, b.as_slice()))
            .collect();
        let table = sanitize_gpkg_table_name(&format!(
            "wb_{}_r{}_z{zoom}",
            rel.release_date.to_iso(),
            rel.release_num
        ));
        writer.add_layer(&table, GpkgTileCrs::Epsg3857WebMercator, zoom, &refs)?;
    }
    writer.finish()
}

/// Packs Google Earth imagery into an MBTiles 1.3 archive by rendering Web Mercator XYZ tiles.
pub async fn pack_google_mbtiles(
    engine: &GehiEngine,
    aoi: &Aoi,
    zoom: u8,
    resolve_opts: &ResolveOptions,
    name: &str,
    out_path: &Path,
    overwrite: bool,
) -> Result<MbtilesWriteReport> {
    let xyz_tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if xyz_tiles.is_empty() {
        return Err(GehiError::no_data(format!(
            "AOI produced zero Web Mercator XYZ tiles at zoom {zoom}"
        )));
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

    let target_date = match resolve_opts.target_date {
        Some(d) => d,
        None => PackedDate::parse_iso("2099-12-31")?,
    };
    let effective_policy = if resolve_opts.target_date.is_some() {
        resolve_opts.match_policy
    } else {
        DateMatchPolicy::OnOrBefore
    };
    let mut owned: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(xyz_tiles.len());
    for tile in xyz_tiles {
        let rendered = engine
            .render_xyz_tile(target_date, tile.z, tile.x, tile.y, effective_policy)
            .await?;
        owned.push((tile.x, tile.y, rendered.png_bytes));
    }
    let refs: Vec<(u32, u32, &[u8])> = owned
        .iter()
        .map(|(c, r, b)| (*c, *r, b.as_slice()))
        .collect();
    writer.add_tiles(zoom, &refs)?;
    writer.finish()
}

/// Packs Esri Wayback imagery into an MBTiles 1.3 archive (lossless raw JPEG BLOBs).
pub async fn pack_wayback_mbtiles(
    client: &WaybackClient,
    aoi: &Aoi,
    zoom: u8,
    release: &WaybackRelease,
    name: &str,
    out_path: &Path,
    overwrite: bool,
) -> Result<MbtilesWriteReport> {
    let xyz_tiles = aoi_to_xyz_tiles(aoi, zoom)?;
    if xyz_tiles.is_empty() {
        return Err(GehiError::no_data(format!(
            "AOI produced zero Wayback tiles at zoom {zoom}"
        )));
    }
    let mut writer = MbtilesWriter::create(
        out_path,
        MbtilesOptions {
            name: name.to_owned(),
            format: Some("jpg".to_owned()),
            description: Some(format!(
                "Esri World Imagery Wayback {} (#{})",
                release.release_date.to_iso(),
                release.release_num
            )),
            overwrite,
        },
    )?;

    let mut owned: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(xyz_tiles.len());
    for tile in xyz_tiles {
        if let Ok(bytes) = client.fetch_tile_jpeg(release, tile).await {
            owned.push((tile.x, tile.y, bytes));
        }
    }
    if owned.is_empty() {
        return Err(GehiError::no_data(format!(
            "No Wayback tiles fetched for release {}",
            release.release_num
        )));
    }
    let refs: Vec<(u32, u32, &[u8])> = owned
        .iter()
        .map(|(c, r, b)| (*c, *r, b.as_slice()))
        .collect();
    writer.add_tiles(zoom, &refs)?;
    writer.finish()
}
