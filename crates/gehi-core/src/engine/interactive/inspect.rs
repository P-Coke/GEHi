//! Interactive Tile Identify probes and viewport QA grid metadata inspection (zero imagery HTTP).

use super::{
    ProviderFilter, TileIdentifyReport, ViewportQaGrid, XyzRenderOptions,
    compute_effective_source_zoom, resolve_interactive_node,
};
use crate::bfs::fetch_packets_bfs;
use crate::engine::GehiEngine;
use crate::engine::resolve::{signed_days_diff, validate_fallback_levels};
use crate::error::Result;
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use std::collections::BTreeSet;

impl GehiEngine {
    /// Identifies the exact Keyhole tile metadata at `(lon, lat)` for zoom `z` and `opts`
    /// using cached `qp-*` quadtree packets (zero imagery HTTP requests).
    pub async fn identify_point_tile(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
        opts: &XyzRenderOptions,
    ) -> Result<TileIdentifyReport> {
        validate_fallback_levels(opts.fallback_levels)?;
        let effective_zoom =
            compute_effective_source_zoom(z, opts.source_zoom_override, opts.zoom_offset, false);
        let target_tile = KeyholeTile::from_lon_lat(lon, lat, effective_zoom)?;
        let loaded = self.ensure_dbroot(false).await?;
        let provider_filter = ProviderFilter::new(&opts.provider_include, &opts.provider_exclude);

        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            std::slice::from_ref(&target_tile),
            opts.fallback_levels,
            None,
        )
        .await?;

        let resolved =
            resolve_interactive_node(&loaded.parsed, &tree, &target_tile, opts, &provider_filter);

        // Collect all available historical dates at the resolved tile (or target tile if found).
        let available_dates: Vec<String> = {
            let mut set = BTreeSet::new();
            let inspect_tile = resolved
                .as_ref()
                .map(|r| &r.got_tile)
                .unwrap_or(&target_tile);
            if let Some(node) = tree.get_node(inspect_tile) {
                for rec in &node.dated_tiles {
                    if provider_filter.accepts(&loaded.parsed, rec.provider) {
                        set.insert(rec.packed_date.to_iso());
                    }
                }
            }
            // Also include any dates directly on target_tile if resolved fell back to an ancestor.
            if let Some(node) = tree.get_node(&target_tile) {
                for rec in &node.dated_tiles {
                    if provider_filter.accepts(&loaded.parsed, rec.provider) {
                        set.insert(rec.packed_date.to_iso());
                    }
                }
            }
            set.into_iter().collect()
        };

        let source_name = if opts.default_layer_only {
            "google_default"
        } else {
            "google"
        }
        .to_owned();

        if let Some(res) = resolved {
            let primary = &res.candidates[0];
            let actual_date = if primary.is_default_layer && primary.packed_date.0 == 0 {
                None
            } else {
                Some(primary.packed_date.to_iso())
            };
            let date_diff_days = match (opts.target_date, primary.packed_date) {
                (Some(td), pd) if pd.0 > 0 => Some(signed_days_diff(pd, td)),
                _ => None,
            };
            let fallback_depth = target_tile.level.saturating_sub(res.got_tile.level);
            Ok(TileIdentifyReport {
                source: source_name,
                lon,
                lat,
                requested_zoom: z,
                effective_zoom,
                target_date: opts.target_date.map(PackedDate::to_iso),
                match_policy: opts.match_policy,
                found: true,
                target_tile_id: target_tile.path.clone(),
                got_tile_id: Some(res.got_tile.path.clone()),
                got_level: Some(res.got_tile.level),
                is_fallback_zoom: res.is_fallback_zoom,
                fallback_depth,
                is_default_layer: res.is_default_layer,
                actual_date,
                date_diff_days,
                epoch: Some(primary.epoch),
                provider_id: if primary.provider != 0 {
                    Some(primary.provider)
                } else {
                    None
                },
                copyright: res.copyright,
                release_num: None,
                item_title: None,
                tile_bounds: res.got_tile.bounds(),
                available_dates,
                qp_requests_http: tree.stats.qp_requests_http,
                qp_cache_hits: tree.stats.qp_cache_hits,
            })
        } else {
            Ok(TileIdentifyReport {
                source: source_name,
                lon,
                lat,
                requested_zoom: z,
                effective_zoom,
                target_date: opts.target_date.map(PackedDate::to_iso),
                match_policy: opts.match_policy,
                found: false,
                target_tile_id: target_tile.path.clone(),
                got_tile_id: None,
                got_level: None,
                is_fallback_zoom: false,
                fallback_depth: 0,
                is_default_layer: false,
                actual_date: None,
                date_diff_days: None,
                epoch: None,
                provider_id: None,
                copyright: None,
                release_num: None,
                item_title: None,
                tile_bounds: target_tile.bounds(),
                available_dates,
                qp_requests_http: tree.stats.qp_requests_http,
                qp_cache_hits: tree.stats.qp_cache_hits,
            })
        }
    }

    /// Inspects per-tile resolution metadata across a viewport AOI (zero imagery HTTP requests),
    /// returning a GeoJSON `FeatureCollection` suitable for QGIS seamline / age / fallback QA overlays.
    pub async fn inspect_viewport_tiles(
        &self,
        aoi: &Aoi,
        z: u8,
        opts: &XyzRenderOptions,
        max_tiles: Option<usize>,
    ) -> Result<ViewportQaGrid> {
        validate_fallback_levels(opts.fallback_levels)?;
        let effective_zoom =
            compute_effective_source_zoom(z, opts.source_zoom_override, opts.zoom_offset, false);
        let guard_limit = max_tiles.or(Some(2048));
        let tiles = self.enumerate_tiles_with_budget(aoi, effective_zoom, guard_limit, false)?;
        let loaded = self.ensure_dbroot(false).await?;
        let provider_filter = ProviderFilter::new(&opts.provider_include, &opts.provider_exclude);

        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &tiles,
            opts.fallback_levels,
            None,
        )
        .await?;

        let mut features = Vec::with_capacity(tiles.len());
        let mut resolved_tiles = 0usize;
        let mut fallback_tiles = 0usize;
        let mut default_layer_tiles = 0usize;
        let mut unique_dates: BTreeSet<String> = BTreeSet::new();

        for tile in &tiles {
            let tb = tile.bounds();
            let resolved =
                resolve_interactive_node(&loaded.parsed, &tree, tile, opts, &provider_filter);

            let props = if let Some(res) = resolved {
                resolved_tiles += 1;
                if res.is_fallback_zoom {
                    fallback_tiles += 1;
                }
                if res.is_default_layer {
                    default_layer_tiles += 1;
                }
                let primary = &res.candidates[0];
                let actual_date = if primary.is_default_layer && primary.packed_date.0 == 0 {
                    None
                } else {
                    let iso = primary.packed_date.to_iso();
                    unique_dates.insert(iso.clone());
                    Some(iso)
                };
                let date_diff_days = match (opts.target_date, primary.packed_date) {
                    (Some(td), pd) if pd.0 > 0 => Some(signed_days_diff(pd, td)),
                    _ => None,
                };
                serde_json::json!({
                    "found": true,
                    "tile_path": tile.path,
                    "got_tile_path": res.got_tile.path,
                    "target_level": tile.level,
                    "got_level": res.got_tile.level,
                    "is_fallback": res.is_fallback_zoom,
                    "fallback_depth": tile.level.saturating_sub(res.got_tile.level),
                    "is_default_layer": res.is_default_layer,
                    "actual_date": actual_date,
                    "date_diff_days": date_diff_days,
                    "epoch": primary.epoch,
                    "provider_id": primary.provider,
                    "copyright": res.copyright
                })
            } else {
                serde_json::json!({
                    "found": false,
                    "tile_path": tile.path,
                    "got_tile_path": null,
                    "target_level": tile.level,
                    "got_level": null,
                    "is_fallback": false,
                    "fallback_depth": 0,
                    "is_default_layer": false,
                    "actual_date": null,
                    "date_diff_days": null,
                    "epoch": null,
                    "provider_id": null,
                    "copyright": null
                })
            };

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
                "properties": props
            }));
        }

        let total_tiles = tiles.len();
        let missing_tiles = total_tiles.saturating_sub(resolved_tiles);

        Ok(ViewportQaGrid {
            source: if opts.default_layer_only {
                "google_default"
            } else {
                "google"
            }
            .to_owned(),
            requested_zoom: z,
            effective_zoom,
            target_date: opts.target_date.map(PackedDate::to_iso),
            match_policy: opts.match_policy,
            total_tiles,
            resolved_tiles,
            fallback_tiles,
            default_layer_tiles,
            missing_tiles,
            unique_dates: unique_dates.into_iter().collect(),
            geojson: serde_json::json!({
                "type": "FeatureCollection",
                "features": features
            }),
        })
    }
}
