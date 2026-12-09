//! Point history queries, AOI availability queries, and engine diagnostics (`doctor`).

use crate::bfs::fetch_packets_bfs;
use crate::engine::GehiEngine;
use crate::engine::config::AvailabilityOptions;
use crate::engine::resolve::date_in_range;
use crate::engine::types::{
    AvailabilityResult, DateCoverage, DoctorReport, PointQueryResult, ZoomPointInfo,
};
use crate::error::{GehiError, Result};
use crate::raster::discover_gdalwarp;
use crate::tile::{Aoi, KeyholeTile, MAX_LEVEL, PackedDate};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

impl GehiEngine {
    /// Verifies upstream connectivity (`dbRoot.v5`), cache health, egress metrics, and `gdalwarp` discovery.
    pub async fn doctor(&self) -> Result<DoctorReport> {
        let started = Instant::now();
        let (dbroot, dbroot_error) = match self.dbroot_info(false).await {
            Ok(info) => (Some(info), None),
            Err(err) => (None, Some(err.to_string())),
        };
        let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;

        let cache_stats = self.cache.stats().await?;
        let egress_metrics = self.egress.metrics();
        let gdalwarp_path = discover_gdalwarp(self.config.gdalwarp_bin.as_deref());

        Ok(DoctorReport {
            healthy: dbroot.is_some() && cache_stats.total_sqlite_lock_errors == 0,
            dbroot,
            dbroot_error,
            egress_count: self.egress.egress_count(),
            egress_metrics,
            cache_stats,
            gdalwarp_path,
            rtt_ms,
        })
    }

    /// Queries available historical imagery dates for a geographic point `(lon, lat)` across
    /// `min_zoom..=max_zoom` in a single deduplicated BFS pass (zero duplicate packet requests).
    pub async fn query_point(
        &self,
        lon: f64,
        lat: f64,
        min_zoom: u8,
        max_zoom: u8,
        fallback_levels: u8,
    ) -> Result<PointQueryResult> {
        if min_zoom > max_zoom {
            return Err(GehiError::invalid_input(format!(
                "min_zoom ({min_zoom}) cannot exceed max_zoom ({max_zoom})"
            )));
        }
        if max_zoom > MAX_LEVEL {
            return Err(GehiError::invalid_input(format!(
                "max_zoom ({max_zoom}) exceeds MAX_LEVEL ({MAX_LEVEL})"
            )));
        }

        let mut zoom_tiles = Vec::with_capacity(usize::from(max_zoom - min_zoom) + 1);
        for z in min_zoom..=max_zoom {
            zoom_tiles.push(KeyholeTile::from_lon_lat(lon, lat, z)?);
        }

        let loaded = self.ensure_dbroot(false).await?;
        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &zoom_tiles,
            fallback_levels,
            None,
        )
        .await?;

        let mut all_dates: BTreeSet<String> = BTreeSet::new();
        let mut per_zoom = Vec::with_capacity(zoom_tiles.len());

        for tile in &zoom_tiles {
            if let Some((got, node)) = tree
                .resolve_tile_with_fallback(tile, fallback_levels, |n| !n.dated_tiles.is_empty())
            {
                let dates: Vec<String> = node
                    .dated_tiles
                    .iter()
                    .map(|r| r.packed_date.to_iso())
                    .collect();
                for d in &dates {
                    all_dates.insert(d.clone());
                }
                per_zoom.push(ZoomPointInfo {
                    zoom: tile.level,
                    tile_path: tile.path.clone(),
                    got_tile_path: Some(got.path.clone()),
                    is_fallback: got.level < tile.level,
                    dates,
                    dated_tiles: node.dated_tiles.clone(),
                });
            } else {
                per_zoom.push(ZoomPointInfo {
                    zoom: tile.level,
                    tile_path: tile.path.clone(),
                    got_tile_path: None,
                    is_fallback: false,
                    dates: Vec::new(),
                    dated_tiles: Vec::new(),
                });
            }
        }

        Ok(PointQueryResult {
            lon,
            lat,
            min_zoom,
            max_zoom,
            all_dates: all_dates.into_iter().collect(),
            per_zoom,
            qp_requests_http: tree.stats.qp_requests_http,
            qp_cache_hits: tree.stats.qp_cache_hits,
            qp_packets_unique: tree.stats.qp_packets_unique,
        })
    }

    /// Queries available historical dates and tile coverage ratios across an AOI at `zoom`,
    /// enforcing the engine's `default_max_tiles` guardrail.
    pub async fn query_availability(
        &self,
        aoi: &Aoi,
        zoom: u8,
        opts: &AvailabilityOptions,
    ) -> Result<AvailabilityResult> {
        self.query_availability_with_limit(aoi, zoom, opts, None, false)
            .await
    }

    /// Queries available historical dates and tile coverage ratios across an AOI at `zoom`
    /// with an optional `max_tiles` guardrail override.
    pub async fn query_availability_with_limit(
        &self,
        aoi: &Aoi,
        zoom: u8,
        opts: &AvailabilityOptions,
        max_tiles: Option<usize>,
        force_no_limit: bool,
    ) -> Result<AvailabilityResult> {
        let tiles = self.enumerate_tiles_with_budget(aoi, zoom, max_tiles, force_no_limit)?;
        let loaded = self.ensure_dbroot(false).await?;
        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &tiles,
            opts.fallback_levels,
            None,
        )
        .await?;

        let total_tiles = tiles.len();
        let mut tiles_with_data = 0usize;
        let mut per_date: BTreeMap<PackedDate, (usize, BTreeSet<u32>)> = BTreeMap::new();
        let mut features: Vec<serde_json::Value> = if opts.include_geojson {
            Vec::with_capacity(total_tiles)
        } else {
            Vec::new()
        };

        for tile in &tiles {
            let resolved = tree.resolve_tile_with_fallback(tile, opts.fallback_levels, |n| {
                n.dated_tiles
                    .iter()
                    .any(|r| date_in_range(r.packed_date, opts.start_date, opts.end_date))
            });

            let mut tile_dates: Vec<String> = Vec::new();
            let got_path = resolved.as_ref().map(|(g, _)| g.path.clone());

            if let Some((_, node)) = resolved {
                let mut matched_any = false;
                for rec in &node.dated_tiles {
                    if !date_in_range(rec.packed_date, opts.start_date, opts.end_date) {
                        continue;
                    }
                    matched_any = true;
                    tile_dates.push(rec.packed_date.to_iso());
                    let entry = per_date
                        .entry(rec.packed_date)
                        .or_insert_with(|| (0, BTreeSet::new()));
                    entry.0 += 1;
                    entry.1.insert(rec.provider);
                }
                if matched_any {
                    tiles_with_data += 1;
                }
            }

            if opts.include_geojson {
                let tb = tile.bounds();
                features.push(serde_json::json!({
                    "type": "Feature",
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [[
                            [tb.west, tb.south],
                            [tb.east, tb.south],
                            [tb.east, tb.north],
                            [tb.west, tb.north],
                            [tb.west, tb.south]
                        ]]
                    },
                    "properties": {
                        "tile_path": tile.path,
                        "got_tile_path": got_path,
                        "zoom": tile.level,
                        "date_count": tile_dates.len(),
                        "latest_date": tile_dates.last().cloned(),
                        "dates": tile_dates
                    }
                }));
            }
        }

        let denom = total_tiles.max(1) as f64;
        let dates: Vec<DateCoverage> = per_date
            .into_iter()
            .map(|(packed_date, (tile_count, providers))| DateCoverage {
                date: packed_date.to_iso(),
                packed_date,
                tile_count,
                coverage_ratio: tile_count as f64 / denom,
                providers: providers.into_iter().collect(),
            })
            .collect();

        let geojson = if opts.include_geojson {
            Some(serde_json::json!({
                "type": "FeatureCollection",
                "features": features
            }))
        } else {
            None
        };

        Ok(AvailabilityResult {
            zoom,
            bounds: aoi.bounds(),
            total_tiles,
            tiles_with_data,
            dates,
            geojson,
            qp_requests_http: tree.stats.qp_requests_http,
            qp_cache_hits: tree.stats.qp_cache_hits,
        })
    }
}
