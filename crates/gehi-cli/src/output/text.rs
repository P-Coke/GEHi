use super::{
    CacheClearOutput, CatalogOutput, CommandOutput, DatesAoiOutput, DatesPointOutput,
    DatesUnifiedOutput, DatesWaybackOutput, DownloadGpkgOutput, DownloadMbtilesOutput,
    DownloadSingleOutput, DownloadWaybackOutput, MultiDownloadOutput, PlanWaybackOutput,
};
use gehi_core::{CacheStats, DoctorReport, DownloadPlan, DumpReport, PruneReport};

pub(super) fn format_command_output(output: &CommandOutput) -> String {
    match output {
        CommandOutput::Doctor(r) => format_doctor_text(r),
        CommandOutput::DatesPoint(r) => format_dates_point_text(r),
        CommandOutput::DatesAoi(r) => format_dates_aoi_text(r),
        CommandOutput::DatesWayback(r) => format_dates_wayback_text(r),
        CommandOutput::DatesUnified(r) => format_dates_unified_text(r),
        CommandOutput::Catalog(r) => format_catalog_text(r),
        CommandOutput::Plan(p) => format_plan_text(p),
        CommandOutput::PlanWayback(p) => format_plan_wayback_text(p),
        CommandOutput::PlanMultiSource(p) => format!(
            "{}\n\n{}",
            format_plan_text(&p.google),
            format_plan_wayback_text(&p.wayback)
        ),
        CommandOutput::DownloadSingle(r) => format_download_text(r),
        CommandOutput::DownloadWayback(r) => format_download_wayback_text(r),
        CommandOutput::DownloadGpkg(r) => format_download_gpkg_text(r),
        CommandOutput::DownloadMbtiles(r) => format_download_mbtiles_text(r),
        CommandOutput::DownloadMulti(m) => format_multi_text("Download", m),
        CommandOutput::Batch(m) => format_multi_text("Batch", m),
        CommandOutput::Dump(r) => format_dump_text(r),
        CommandOutput::CacheStats(s) => format_cache_stats_text(s),
        CommandOutput::CachePrune(p) => format_cache_prune_text(p),
        CommandOutput::CacheClear(c) => format_cache_clear_text(c),
    }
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
        "  Raster: {}x{}x{} ({}), compression={}, snapped={}, size={}\n",
        r.width,
        r.height,
        r.bands,
        r.crs,
        r.effective_compression,
        r.grid_snapped_to_tiles,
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
    if let Some(ref stac) = out_rep.stac_path {
        out.push_str(&format!("  STAC: {}\n", stac.display()));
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
        "  Raster: {}x{}x{} ({}), compression={}, snapped={}, tiles={}, size={}\n",
        r.width,
        r.height,
        r.bands,
        r.crs,
        r.effective_compression,
        r.grid_snapped_to_tiles,
        r.tiles_written,
        format_bytes(r.bytes_written)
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
    if let Some(ref stac) = out_rep.stac_path {
        out.push_str(&format!("  STAC: {}\n", stac.display()));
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
    if let Some(ref stac) = m.stac_collection_path {
        out.push_str(&format!("  STAC collection: {}\n", stac.display()));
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
