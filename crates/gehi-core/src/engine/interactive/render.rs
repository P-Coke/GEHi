//! Real-time XYZ tile rendering, point-centered filmstrip patch rendering, and interactive
//! decoded-tile L1 fetching / packet pre-warming.

use super::{
    EncodedXyzTile, ProviderFilter, XyzRenderOptions, compute_effective_source_zoom,
    encode_rendered_pixels, resolve_interactive_node, validate_xyz_tile_size,
};
use crate::bfs::fetch_packets_bfs;
use crate::engine::resolve::{TileDecodeMode, fetch_candidate_chain_ex, validate_fallback_levels};
use crate::engine::{DecodedTileCacheKey, GehiEngine};
use crate::error::{GehiError, Result};
use crate::proto::{DatedTileRecord, Keystream};
use crate::raster::{
    RgbTile, point_patch_grid, render_separable_grid, render_xyz_pixels_fast_sized, xyz_tile_bounds,
};
use crate::tile::{Aoi, KeyholeTile, MAX_LEVEL};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use tokio::task::JoinSet;

struct InteractiveFetchedTiles {
    tiles: Vec<(KeyholeTile, Arc<RgbTile>)>,
    actual_dates: Vec<String>,
    min_got_level: Option<u8>,
    max_got_level: Option<u8>,
    used_default_layer: bool,
}

impl InteractiveFetchedTiles {
    fn empty() -> Self {
        Self {
            tiles: Vec::new(),
            actual_dates: Vec::new(),
            min_got_level: None,
            max_got_level: None,
            used_default_layer: false,
        }
    }
}

impl GehiEngine {
    /// Background pre-warm hook invoked on server startup to prime `dbRoot.v5` and all persistent
    /// HTTP/2 client connections to both `khmdb.google.com` and `kh.google.com`.
    pub async fn prewarm(&self) -> Result<()> {
        let _ = self.ensure_dbroot(false).await?;
        let urls = match self.config.base_url_override.as_deref() {
            Some(base) => vec![format!(
                "{}/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
                base.trim_end_matches('/')
            )],
            None => vec![
                crate::proto::DBROOT_URL.to_owned(),
                "https://kh.google.com/flatfile?f1-0-i.1".to_owned(),
            ],
        };
        self.egress.spawn_prewarm(urls);
        Ok(())
    }

    /// Performs a single joint 4-level `qp-*` BFS pass over `aoi` at `zoom` (zero imagery HTTP)
    /// to warm `PacketFetcher`'s in-memory parsed-packet cache and `meta.sqlite`.
    ///
    /// Returns the number of HTTP `qp-*` packet requests issued.
    pub async fn warm_packets_for_aoi(
        &self,
        aoi: &Aoi,
        zoom: u8,
        fallback_levels: u8,
        max_tiles: Option<usize>,
    ) -> Result<u64> {
        validate_fallback_levels(fallback_levels)?;
        let limit = max_tiles.or(Some(1024));
        let tiles = self.enumerate_tiles_with_budget(aoi, zoom, limit, false)?;
        if tiles.is_empty() {
            return Ok(0);
        }
        let loaded = self.ensure_dbroot(false).await?;
        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &tiles,
            fallback_levels,
            None,
        )
        .await?;
        Ok(tree.stats.qp_requests_http)
    }

    /// High-performance interactive Web Mercator (`EPSG:3857`) XYZ tile renderer with:
    /// - Zoom Lock / relative zoom offset support
    /// - Optional `default_imagery_epoch` global/ocean fallback
    /// - Decoded `Arc<RgbTile>` L1 reuse across adjacent XYZ rows
    /// - Single-pass separable 16.16 fixed-point bilinear reprojection on `spawn_blocking`
    /// - TurboJPEG SIMD JPEG encoding (opaque) / fast-Deflate PNG encoding (transparent)
    pub async fn render_xyz_tile_with_options(
        &self,
        z: u8,
        x: u32,
        y: u32,
        opts: &XyzRenderOptions,
    ) -> Result<EncodedXyzTile> {
        validate_fallback_levels(opts.fallback_levels)?;
        let tile_size = validate_xyz_tile_size(opts.tile_size)?;
        let bounds = xyz_tile_bounds(z, x, y)?;
        // A 512×512 tile at XYZ zoom `z` has 2× linear resolution (= standard 256px zoom `z + 1`).
        let base_z = if tile_size == 512 {
            z.saturating_add(1).min(MAX_LEVEL)
        } else {
            z
        };
        let source_zoom = compute_effective_source_zoom(
            base_z,
            opts.source_zoom_override,
            opts.zoom_offset,
            true,
        );
        let aoi = Aoi::from_bbox(bounds);

        let fetched = self
            .resolve_and_fetch_interactive_tiles(&aoi, source_zoom, opts)
            .await?;

        let source_tiles = fetched.tiles.len();
        let actual_dates = fetched.actual_dates;
        let min_got_level = fetched.min_got_level;
        let max_got_level = fetched.max_got_level;
        let used_default_layer = fetched.used_default_layer;
        let output_format = opts.output_format;
        let quality = opts.jpeg_quality.clamp(40, 100);
        let decoded_tiles = fetched.tiles;

        let _permit = self
            .decode_sem
            .acquire()
            .await
            .map_err(|_| GehiError::cancelled("Tile encode semaphore closed"))?;

        let (bytes, content_type, has_transparency) =
            tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str, bool)> {
                let borrowed: Vec<(KeyholeTile, &RgbTile)> = decoded_tiles
                    .iter()
                    .map(|(t, rgb)| (t.clone(), rgb.as_ref()))
                    .collect();
                let pixels = render_xyz_pixels_fast_sized(z, x, y, tile_size, &borrowed)?;
                encode_rendered_pixels(&pixels, output_format, quality)
            })
            .await
            .map_err(|e| GehiError::io(format!("XYZ tile render task failed: {e}")))??;

        Ok(EncodedXyzTile {
            z,
            x,
            y,
            width: tile_size,
            height: tile_size,
            bytes,
            content_type,
            has_transparency,
            source_tiles,
            actual_dates,
            min_got_level,
            max_got_level,
            used_default_layer,
        })
    }

    /// Renders a centered `size × size` Web Mercator patch around `(lon, lat)` at zoom `z`
    /// for the Point Filmstrip multi-date comparison wall.
    pub async fn render_point_patch(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
        size: u32,
        opts: &XyzRenderOptions,
    ) -> Result<EncodedXyzTile> {
        validate_fallback_levels(opts.fallback_levels)?;
        let (bounds, lons, lats) = point_patch_grid(lon, lat, z, size)?;
        let source_zoom =
            compute_effective_source_zoom(z, opts.source_zoom_override, opts.zoom_offset, true);
        let aoi = Aoi::from_bbox(bounds);

        let fetched = self
            .resolve_and_fetch_interactive_tiles(&aoi, source_zoom, opts)
            .await?;

        let source_tiles = fetched.tiles.len();
        let actual_dates = fetched.actual_dates;
        let min_got_level = fetched.min_got_level;
        let max_got_level = fetched.max_got_level;
        let used_default_layer = fetched.used_default_layer;
        let output_format = opts.output_format;
        let quality = opts.jpeg_quality.clamp(40, 100);
        let decoded_tiles = fetched.tiles;

        let _permit = self
            .decode_sem
            .acquire()
            .await
            .map_err(|_| GehiError::cancelled("Patch encode semaphore closed"))?;

        let (bytes, content_type, has_transparency) =
            tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, &'static str, bool)> {
                let borrowed: Vec<(KeyholeTile, &RgbTile)> = decoded_tiles
                    .iter()
                    .map(|(t, rgb)| (t.clone(), rgb.as_ref()))
                    .collect();
                let pixels = render_separable_grid(&lons, &lats, &borrowed);
                encode_rendered_pixels(&pixels, output_format, quality)
            })
            .await
            .map_err(|e| GehiError::io(format!("Point patch render task failed: {e}")))??;

        Ok(EncodedXyzTile {
            z,
            x: 0,
            y: 0,
            width: size,
            height: size,
            bytes,
            content_type,
            has_transparency,
            source_tiles,
            actual_dates,
            min_got_level,
            max_got_level,
            used_default_layer,
        })
    }

    async fn resolve_and_fetch_interactive_tiles(
        &self,
        aoi: &Aoi,
        source_zoom: u8,
        opts: &XyzRenderOptions,
    ) -> Result<InteractiveFetchedTiles> {
        let target_tiles = aoi.tiles_for_zoom(source_zoom)?;
        let loaded = self.ensure_dbroot(false).await?;
        let provider_filter = ProviderFilter::new(&opts.provider_include, &opts.provider_exclude);

        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            loaded.parsed.quadtree_version,
            &loaded.parsed.keystream,
            &target_tiles,
            opts.fallback_levels,
            None,
        )
        .await?;

        // Deduplicate by unique `got_tile.path` so sibling target tiles sharing an ancestor
        // only fetch and warp that ancestor once.
        let mut unique_sources: Vec<(KeyholeTile, Vec<DatedTileRecord>)> = Vec::new();
        let mut seen_paths: HashSet<String> = HashSet::new();

        for tile in &target_tiles {
            if let Some(res) =
                resolve_interactive_node(&loaded.parsed, &tree, tile, opts, &provider_filter)
                && seen_paths.insert(res.got_tile.path.clone())
            {
                unique_sources.push((res.got_tile, res.candidates));
            }
        }

        if unique_sources.is_empty() {
            return Ok(InteractiveFetchedTiles::empty());
        }

        let fetched = self
            .fetch_decoded_sources_interactive(unique_sources, &loaded.parsed.keystream)
            .await?;

        let mut actual_dates = BTreeSet::new();
        let mut min_got_level: Option<u8> = None;
        let mut max_got_level: Option<u8> = None;
        let mut used_default_layer = false;
        let mut tiles = Vec::with_capacity(fetched.len());

        for (got_tile, rec, rgb) in fetched {
            if rec.is_default_layer {
                used_default_layer = true;
            }
            if rec.packed_date.0 > 0 {
                actual_dates.insert(rec.packed_date.to_iso());
            }
            min_got_level = Some(min_got_level.map_or(got_tile.level, |m| m.min(got_tile.level)));
            max_got_level = Some(max_got_level.map_or(got_tile.level, |m| m.max(got_tile.level)));
            tiles.push((got_tile, rgb));
        }

        Ok(InteractiveFetchedTiles {
            tiles,
            actual_dates: actual_dates.into_iter().collect(),
            min_got_level,
            max_got_level,
            used_default_layer,
        })
    }

    async fn fetch_decoded_sources_interactive(
        &self,
        sources: Vec<(KeyholeTile, Vec<DatedTileRecord>)>,
        keystream: &Arc<Keystream>,
    ) -> Result<Vec<(KeyholeTile, DatedTileRecord, Arc<RgbTile>)>> {
        let mut out: Vec<Option<(KeyholeTile, DatedTileRecord, Arc<RgbTile>)>> =
            vec![None; sources.len()];
        let mut to_fetch: Vec<(usize, KeyholeTile, Vec<DatedTileRecord>)> = Vec::new();

        // Fast path: check decoded RGB L1 cache first (avoids duplicate JPEG decode across adjacent XYZ rows).
        if let Some(ref decoded_cache) = self.decoded_tiles {
            for (idx, (got_tile, candidates)) in sources.into_iter().enumerate() {
                if let Some(primary) = candidates.first() {
                    let is_default = primary.is_default_layer || primary.provider == 0;
                    let cache_date = if is_default { 0 } else { primary.packed_date.0 };
                    let key: DecodedTileCacheKey =
                        (got_tile.path.clone(), primary.epoch, cache_date, is_default);
                    if let Some(rgb) = decoded_cache.get(&key).await {
                        out[idx] = Some((got_tile, primary.clone(), rgb));
                        continue;
                    }
                }
                to_fetch.push((idx, got_tile, candidates));
            }
        } else {
            for (idx, (got_tile, candidates)) in sources.into_iter().enumerate() {
                to_fetch.push((idx, got_tile, candidates));
            }
        }

        if !to_fetch.is_empty() {
            type InteractiveFetchOutput = (
                usize,
                KeyholeTile,
                Result<Option<(DatedTileRecord, Arc<RgbTile>)>>,
            );
            let mut join_set: JoinSet<InteractiveFetchOutput> = JoinSet::new();

            for (idx, got_tile, candidates) in to_fetch {
                let egress = Arc::clone(&self.egress);
                let cache = Arc::clone(&self.cache);
                let telemetry = Arc::clone(&self.telemetry);
                let decode_sem = Arc::clone(&self.decode_sem);
                let base_override = self.config.base_url_override.clone();
                let ks = Arc::clone(keystream);
                let decoded_cache = self.decoded_tiles.clone();

                join_set.spawn(async move {
                    let res = fetch_candidate_chain_ex(
                        &egress,
                        &cache,
                        &telemetry,
                        None,
                        &decode_sem,
                        base_override.as_deref(),
                        &got_tile.path,
                        &candidates,
                        &ks,
                        TileDecodeMode::DecodeOwned,
                        true, // prefer_fast: lowest-RTT egress + tail-latency hedging
                    )
                    .await;

                    let mapped = match res {
                        Ok(Some((rec, _jpeg, Some(decoded_rgb), _from_cache))) => {
                            let owned_rgb = match Arc::try_unwrap(decoded_rgb) {
                                Ok(d) => d.into_rgb_tile(),
                                Err(shared) => shared.as_rgb_tile().clone(),
                            };
                            let rgb = Arc::new(owned_rgb);
                            if let Some(dc) = decoded_cache {
                                let is_default = rec.is_default_layer || rec.provider == 0;
                                let cache_date = if is_default { 0 } else { rec.packed_date.0 };
                                let key: DecodedTileCacheKey =
                                    (got_tile.path.clone(), rec.epoch, cache_date, is_default);
                                dc.insert(key, Arc::clone(&rgb)).await;
                            }
                            Ok(Some((rec, rgb)))
                        }
                        Ok(_) => Ok(None),
                        Err(e) => Err(e),
                    };
                    (idx, got_tile, mapped)
                });
            }

            while let Some(joined) = join_set.join_next().await {
                let (idx, got_tile, res) = joined.map_err(|e| {
                    GehiError::network(format!("Interactive tile task join error: {e}"))
                })?;
                match res {
                    Ok(Some((rec, rgb))) => {
                        out[idx] = Some((got_tile, rec, rgb));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        join_set.abort_all();
                        return Err(e);
                    }
                }
            }
        }

        Ok(out.into_iter().flatten().collect())
    }
}
