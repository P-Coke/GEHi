//! Tile resolution, date candidate selection, dry-run planning, and URL-deduplicated tile fetching.

use crate::bfs::{BfsPacketTree, fetch_packets_bfs};
use crate::cache::CacheManager;
use crate::egress::{EgressPool, FetchOutcome};
use crate::engine::GehiEngine;
use crate::engine::config::{DateMatchPolicy, DownloadOptions, ResolveOptions};
use crate::engine::types::{
    DownloadPlan, EngineTelemetry, FetchedSourcePayload, FetchedTile, JobTelemetry, TilePlan,
};
use crate::error::{ErrorCode, GehiError, Result};
use crate::proto::{DatedTileRecord, DbRoot, Keystream};
use crate::raster::{
    PooledRgbTile, RasterGridSpec, ResampleMode, RgbTile, TILE_SIZE, TileBufferPool,
    crop_and_upscale_parent, inspect_jpeg_header, validate_and_decode_jpeg,
    validate_and_decode_jpeg_pooled,
};
use crate::tile::{Aoi, KeyholeTile, PackedDate};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

pub(crate) const ESTIMATED_TILE_JPEG_BYTES: u64 = 22_000;

impl GehiEngine {
    /// Dry-run download planner: resolves `qp-*` packets and checks cache status with **zero imagery HTTP requests**.
    pub async fn plan_download(
        &self,
        aoi: &Aoi,
        zoom: u8,
        opts: &DownloadOptions,
    ) -> Result<DownloadPlan> {
        let use_jpeg_passthrough = opts.jpeg_passthrough
            && !opts.alpha
            && !opts.clip_to_aoi
            && opts.fallback_levels == 0
            && opts.preview_png.is_none()
            && opts.target_crs.is_none();
        let grid = if use_jpeg_passthrough {
            RasterGridSpec::from_bbox_snapped_to_tiles(&aoi.bounds(), zoom)?
        } else {
            RasterGridSpec::from_bbox(&aoi.bounds(), zoom)?
        };
        let tiles = aoi.tiles_for_zoom(zoom)?;
        let effective_max = self.effective_max_tiles(opts.max_tiles, opts.force_no_limit);
        let budget_exceeded = effective_max.is_some_and(|m| tiles.len() > m);
        let recommended_zoom = if let Some(max_t) = effective_max
            && budget_exceeded
        {
            Some(compute_recommended_zoom(aoi, zoom, max_t))
        } else {
            None
        };

        let loaded = self.ensure_dbroot(false).await?;
        let (plans, tree) = self
            .resolve_tiles_from_list(
                &loaded.parsed,
                &tiles,
                opts.target_date,
                opts.match_policy,
                opts.max_date_diff_days,
                opts.fallback_levels,
                None,
                true,
            )
            .await?;

        let total_tiles = plans.len();
        let mut resolved_tiles = 0usize;
        let mut cached_tiles = 0usize;
        let mut exact_date_tiles = 0usize;
        let mut fallback_zoom_tiles = 0usize;
        let mut unique_urls_set: HashSet<String> = HashSet::new();
        let mut uncached_unique_urls: HashSet<String> = HashSet::new();
        let mut actual_dates_set: BTreeSet<String> = BTreeSet::new();

        for plan in &plans {
            if let Some(ref rec) = plan.record {
                resolved_tiles += 1;
                if plan.is_exact_date {
                    exact_date_tiles += 1;
                }
                if plan.is_fallback_zoom {
                    fallback_zoom_tiles += 1;
                }
                if plan.is_cached {
                    cached_tiles += 1;
                }
                actual_dates_set.insert(rec.packed_date.to_iso());
                if let Some(ref url) = plan.url {
                    unique_urls_set.insert(url.clone());
                    if !plan.is_cached {
                        uncached_unique_urls.insert(url.clone());
                    }
                }
            }
        }

        let missing_tiles = total_tiles.saturating_sub(resolved_tiles);
        let unique_urls = unique_urls_set.len();
        let dedup_saved = resolved_tiles.saturating_sub(unique_urls);
        let network_tiles = uncached_unique_urls.len();
        let exact_date_ratio = if resolved_tiles == 0 {
            0.0
        } else {
            exact_date_tiles as f64 / resolved_tiles as f64
        };
        let estimated_bytes = (network_tiles as u64).saturating_mul(ESTIMATED_TILE_JPEG_BYTES);

        Ok(DownloadPlan {
            zoom,
            target_date: opts.target_date.map(PackedDate::to_iso),
            match_policy: opts.match_policy,
            total_tiles,
            resolved_tiles,
            missing_tiles,
            cached_tiles,
            network_tiles,
            unique_urls,
            dedup_saved,
            exact_date_ratio,
            fallback_zoom_tiles,
            actual_dates: actual_dates_set.into_iter().collect(),
            estimated_bytes,
            raster_width: grid.width,
            raster_height: grid.height,
            bounds: grid.bounds(),
            pixel_size: grid.pixel_size,
            budget_exceeded,
            max_tiles: effective_max,
            recommended_zoom,
            qp_requests_http: tree.stats.qp_requests_http,
            qp_cache_hits: tree.stats.qp_cache_hits,
        })
    }

    /// Resolves every Keyhole tile intersecting `aoi` at `zoom` into a [`TilePlan`] (zero imagery HTTP requests).
    pub async fn resolve_tiles(
        &self,
        aoi: &Aoi,
        zoom: u8,
        opts: &ResolveOptions,
    ) -> Result<Vec<TilePlan>> {
        validate_fallback_levels(opts.fallback_levels)?;
        let tiles = if let Some(max_t) = opts.max_tiles {
            self.enumerate_tiles_with_budget(aoi, zoom, Some(max_t), false)?
        } else {
            aoi.tiles_for_zoom(zoom)?
        };
        let loaded = self.ensure_dbroot(false).await?;
        let (plans, _) = self
            .resolve_tiles_from_list(
                &loaded.parsed,
                &tiles,
                opts.target_date,
                opts.match_policy,
                opts.max_date_diff_days,
                opts.fallback_levels,
                None,
                true,
            )
            .await?;
        Ok(plans)
    }

    /// Fetches (and optionally decodes + parent-crops) a batch of [`TilePlan`]s with URL deduplication
    /// and strict JPEG validation before caching.
    pub async fn fetch_tiles(&self, plans: &[TilePlan], decode: bool) -> Result<Vec<FetchedTile>> {
        if plans.is_empty() {
            return Ok(Vec::new());
        }

        let loaded = self.ensure_dbroot(false).await?;

        // Deduplicate unique (got_tile.path, candidates) requests across plans.
        let mut needed_sources: Vec<(String, Vec<DatedTileRecord>)> = Vec::new();
        let mut needed_map: HashMap<String, usize> = HashMap::new();

        for plan in plans {
            if let Some(ref got) = plan.got_tile
                && !plan.candidates.is_empty()
            {
                let key = source_fetch_key(&got.path, &plan.candidates);
                if let std::collections::hash_map::Entry::Vacant(e) = needed_map.entry(key) {
                    let pos = needed_sources.len();
                    e.insert(pos);
                    needed_sources.push((got.path.clone(), plan.candidates.clone()));
                }
            }
        }

        let fetched_sources = self
            .fetch_unique_sources_concurrent(
                needed_sources,
                &loaded.parsed.keystream,
                decode,
                None,
                None,
            )
            .await?;

        let mut out = Vec::with_capacity(plans.len());
        for plan in plans {
            let Some(ref got) = plan.got_tile else {
                out.push(FetchedTile {
                    plan: plan.clone(),
                    actual_record: None,
                    jpeg_bytes: None,
                    rgb: None,
                    from_cache: false,
                    error: Some("No matching tile record in quadtree".to_owned()),
                });
                continue;
            };
            if plan.candidates.is_empty() {
                out.push(FetchedTile {
                    plan: plan.clone(),
                    actual_record: None,
                    jpeg_bytes: None,
                    rgb: None,
                    from_cache: false,
                    error: Some("No matching candidate dates".to_owned()),
                });
                continue;
            }

            let key = source_fetch_key(&got.path, &plan.candidates);
            let idx = needed_map[&key];
            match &fetched_sources[idx] {
                Some((actual_rec, jpeg, rgb_opt, from_cache)) => {
                    let final_rgb = if decode {
                        let parent_rgb = rgb_opt.as_ref().ok_or_else(|| {
                            GehiError::protocol("Expected decoded RGB tile when decode == true")
                        })?;
                        if got.level < plan.target_tile.level {
                            Some(crop_and_upscale_parent(
                                parent_rgb.as_slice(),
                                got,
                                &plan.target_tile,
                                ResampleMode::Nearest,
                            )?)
                        } else {
                            Some((**parent_rgb).clone())
                        }
                    } else {
                        None
                    };

                    out.push(FetchedTile {
                        plan: plan.clone(),
                        actual_record: Some(actual_rec.clone()),
                        jpeg_bytes: Some((**jpeg).clone()),
                        rgb: final_rgb,
                        from_cache: *from_cache,
                        error: None,
                    });
                }
                None => {
                    out.push(FetchedTile {
                        plan: plan.clone(),
                        actual_record: None,
                        jpeg_bytes: None,
                        rgb: None,
                        from_cache: false,
                        error: Some(
                            "All candidate imagery URLs returned 404 or invalid JPEG".to_owned(),
                        ),
                    });
                }
            }
        }

        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resolve_tiles_from_list(
        &self,
        dbroot: &DbRoot,
        tiles: &[KeyholeTile],
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        fallback_levels: u8,
        cancel: Option<&Arc<AtomicBool>>,
        check_cache: bool,
    ) -> Result<(Vec<TilePlan>, BfsPacketTree)> {
        let tree = fetch_packets_bfs(
            &self.packet_fetcher,
            dbroot.quadtree_version,
            &dbroot.keystream,
            tiles,
            fallback_levels,
            cancel,
        )
        .await?;

        let plans = self
            .resolve_tiles_from_tree(
                dbroot,
                &tree,
                tiles,
                target_date,
                match_policy,
                max_date_diff_days,
                fallback_levels,
                check_cache,
            )
            .await?;

        Ok((plans, tree))
    }

    /// Resolves `tiles` against an already-fetched [`BfsPacketTree`] (zero additional packet fetches).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn resolve_tiles_from_tree(
        &self,
        dbroot: &DbRoot,
        tree: &BfsPacketTree,
        tiles: &[KeyholeTile],
        target_date: Option<PackedDate>,
        match_policy: DateMatchPolicy,
        max_date_diff_days: Option<u32>,
        fallback_levels: u8,
        check_cache: bool,
    ) -> Result<Vec<TilePlan>> {
        let mut cache_status_memo: HashMap<(String, u32, u32, bool), bool> = HashMap::new();
        let mut plans = Vec::with_capacity(tiles.len());
        let base_override = self.config.base_url_override.as_deref();

        for tile in tiles {
            let resolved = tree.resolve_tile_with_fallback(tile, fallback_levels, |node| {
                !select_date_candidates(
                    &node.dated_tiles,
                    target_date,
                    match_policy,
                    max_date_diff_days,
                )
                .is_empty()
            });

            if let Some((got_tile, node)) = resolved {
                let candidates = select_date_candidates(
                    &node.dated_tiles,
                    target_date,
                    match_policy,
                    max_date_diff_days,
                );
                let primary = candidates[0].clone();
                let is_default = primary.is_default_layer || primary.provider == 0;
                let is_cached = if check_cache {
                    let cache_date = if is_default { 0 } else { primary.packed_date.0 };
                    let cache_memo_key =
                        (got_tile.path.clone(), primary.epoch, cache_date, is_default);
                    if let Some(&hit) = cache_status_memo.get(&cache_memo_key) {
                        hit
                    } else {
                        // Fast SELECT 1 existence check — never loads full JPEG BLOBs during planning!
                        let hit = self
                            .cache
                            .has_tile(&got_tile.path, primary.epoch, cache_date, is_default)
                            .await?;
                        cache_status_memo.insert(cache_memo_key, hit);
                        hit
                    }
                } else {
                    false
                };

                let url = build_tile_url(
                    base_override,
                    &got_tile.path,
                    primary.epoch,
                    Some(primary.packed_date),
                    is_default,
                );
                let is_fallback_zoom = got_tile.level < tile.level;
                let is_exact_date = target_date.is_none_or(|td| primary.packed_date == td);
                let copyright = if primary.provider != 0 {
                    dbroot.providers.get(&primary.provider).cloned()
                } else {
                    None
                };

                plans.push(TilePlan {
                    target_tile: tile.clone(),
                    got_tile: Some(got_tile),
                    record: Some(primary),
                    candidates,
                    url: Some(url),
                    is_fallback_zoom,
                    is_exact_date,
                    is_cached,
                    copyright,
                });
            } else {
                plans.push(TilePlan {
                    target_tile: tile.clone(),
                    got_tile: None,
                    record: None,
                    candidates: Vec::new(),
                    url: None,
                    is_fallback_zoom: false,
                    is_exact_date: false,
                    is_cached: false,
                    copyright: None,
                });
            }
        }

        Ok(plans)
    }

    pub(crate) async fn fetch_unique_sources_concurrent(
        &self,
        sources: Vec<(String, Vec<DatedTileRecord>)>,
        keystream: &Arc<Keystream>,
        decode: bool,
        cancel: Option<&Arc<AtomicBool>>,
        job_telemetry: Option<&Arc<JobTelemetry>>,
    ) -> Result<Vec<Option<FetchedSourcePayload>>> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }

        let max_in_flight = self.max_tile_in_flight();
        let mut results: Vec<Option<FetchedSourcePayload>> = vec![None; sources.len()];
        let mut join_set: JoinSet<(usize, Result<Option<FetchedSourcePayload>>)> = JoinSet::new();
        let mut iter = sources.into_iter().enumerate();

        let spawn_one = |js: &mut JoinSet<(usize, Result<Option<FetchedSourcePayload>>)>,
                         idx: usize,
                         path: String,
                         candidates: Vec<DatedTileRecord>| {
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let telemetry = Arc::clone(&self.telemetry);
            let job_tel = job_telemetry.cloned();
            let decode_sem = Arc::clone(&self.decode_sem);
            let base_override = self.config.base_url_override.clone();
            let ks = Arc::clone(keystream);
            js.spawn(async move {
                let res = fetch_candidate_chain(
                    &egress,
                    &cache,
                    &telemetry,
                    job_tel.as_deref(),
                    &decode_sem,
                    base_override.as_deref(),
                    &path,
                    &candidates,
                    &ks,
                    decode,
                )
                .await;
                (idx, res)
            });
        };

        for _ in 0..max_in_flight {
            if let Some((idx, (path, candidates))) = iter.next() {
                spawn_one(&mut join_set, idx, path, candidates);
            } else {
                break;
            }
        }

        while let Some(joined) = join_set.join_next().await {
            if is_cancelled(cancel) {
                join_set.abort_all();
                return Err(GehiError::cancelled("Tile download cancelled"));
            }

            let (idx, outcome) = joined
                .map_err(|e| GehiError::network(format!("Tile fetch task join failure: {e}")))?;

            match outcome {
                Ok(payload) => {
                    results[idx] = payload;
                }
                Err(err) => {
                    join_set.abort_all();
                    return Err(err);
                }
            }

            if let Some((next_idx, (path, candidates))) = iter.next() {
                spawn_one(&mut join_set, next_idx, path, candidates);
            }
        }

        Ok(results)
    }

    pub(crate) async fn fetch_single_tile_record(
        &self,
        path: &str,
        epoch: u32,
        packed_date: Option<PackedDate>,
        is_default_layer: bool,
        keystream: &Arc<Keystream>,
        decode: bool,
    ) -> Result<Option<(Vec<u8>, Option<RgbTile>, bool)>> {
        fetch_single_tile_record_impl(
            &self.egress,
            &self.cache,
            &self.telemetry,
            None,
            &self.decode_sem,
            self.config.base_url_override.as_deref(),
            path,
            epoch,
            packed_date,
            is_default_layer,
            keystream,
            decode,
        )
        .await
    }
}

/// Controls whether fetched tiles are fully decoded into RGB (owned or pooled), fully validated
/// without retaining RGB, or header-validated only (zero pixel decode for raw-JPEG pass-through).
#[derive(Clone)]
pub(crate) enum TileDecodeMode {
    ValidateOnly,
    HeaderOnly,
    DecodeOwned,
    DecodePooled(TileBufferPool),
}

/// Decoded 256x256 RGB8 tile backed either by an owned `RgbTile` or a pool-recycled `PooledRgbTile`.
#[derive(Debug)]
pub(crate) enum DecodedRgb {
    Owned(RgbTile),
    Pooled(PooledRgbTile),
}

impl DecodedRgb {
    #[inline]
    pub(crate) fn as_rgb_tile(&self) -> &RgbTile {
        match self {
            Self::Owned(t) => t,
            Self::Pooled(p) => p.as_rgb_tile(),
        }
    }

    #[inline]
    pub(crate) fn into_rgb_tile(self) -> RgbTile {
        match self {
            Self::Owned(t) => t,
            Self::Pooled(p) => p.into_rgb_tile(),
        }
    }
}

pub(crate) type FetchedSourcePayloadEx =
    (DatedTileRecord, Arc<Vec<u8>>, Option<Arc<DecodedRgb>>, bool);

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_candidate_chain(
    egress: &Arc<EgressPool>,
    cache: &Arc<CacheManager>,
    telemetry: &Arc<EngineTelemetry>,
    job_telemetry: Option<&JobTelemetry>,
    decode_sem: &Arc<Semaphore>,
    base_url_override: Option<&str>,
    path: &str,
    candidates: &[DatedTileRecord],
    keystream: &Arc<Keystream>,
    decode: bool,
) -> Result<Option<FetchedSourcePayload>> {
    let mode = if decode {
        TileDecodeMode::DecodeOwned
    } else {
        TileDecodeMode::ValidateOnly
    };
    let res = fetch_candidate_chain_ex(
        egress,
        cache,
        telemetry,
        job_telemetry,
        decode_sem,
        base_url_override,
        path,
        candidates,
        keystream,
        mode,
        false,
    )
    .await?;
    Ok(res.map(|(rec, jpeg, rgb_opt, from_cache)| {
        let owned_rgb = rgb_opt.map(|d| match Arc::try_unwrap(d) {
            Ok(DecodedRgb::Owned(t)) => Arc::new(t),
            Ok(DecodedRgb::Pooled(p)) => Arc::new(p.into_rgb_tile()),
            Err(shared) => Arc::new(shared.as_rgb_tile().clone()),
        });
        (rec, jpeg, owned_rgb, from_cache)
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_candidate_chain_ex(
    egress: &Arc<EgressPool>,
    cache: &Arc<CacheManager>,
    telemetry: &Arc<EngineTelemetry>,
    job_telemetry: Option<&JobTelemetry>,
    decode_sem: &Arc<Semaphore>,
    base_url_override: Option<&str>,
    path: &str,
    candidates: &[DatedTileRecord],
    keystream: &Arc<Keystream>,
    decode_mode: TileDecodeMode,
    prefer_fast: bool,
) -> Result<Option<FetchedSourcePayloadEx>> {
    for candidate in candidates {
        let is_default = candidate.is_default_layer || candidate.provider == 0;
        match fetch_single_tile_record_ex(
            egress,
            cache,
            telemetry,
            job_telemetry,
            decode_sem,
            base_url_override,
            path,
            candidate.epoch,
            Some(candidate.packed_date),
            is_default,
            keystream,
            decode_mode.clone(),
            prefer_fast,
        )
        .await
        {
            Ok(Some((jpeg, rgb_opt, from_cache))) => {
                return Ok(Some((
                    candidate.clone(),
                    jpeg,
                    rgb_opt.map(Arc::new),
                    from_cache,
                )));
            }
            Ok(None) => {
                // Confirmed HTTP 404 -> safe to try next candidate date.
                continue;
            }
            Err(err) if err.code == ErrorCode::Protocol => {
                // Invalid/corrupt JPEG (never cached) -> safe to try next candidate date.
                continue;
            }
            Err(err) => {
                // CRITICAL ANTI-THROTTLE RULE:
                // Never cascade across alternative dates on RateLimited, Network, or Cancelled!
                return Err(err);
            }
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_single_tile_record_impl(
    egress: &Arc<EgressPool>,
    cache: &Arc<CacheManager>,
    telemetry: &Arc<EngineTelemetry>,
    job_telemetry: Option<&JobTelemetry>,
    decode_sem: &Arc<Semaphore>,
    base_url_override: Option<&str>,
    path: &str,
    epoch: u32,
    packed_date: Option<PackedDate>,
    is_default_layer: bool,
    keystream: &Arc<Keystream>,
    decode: bool,
) -> Result<Option<(Vec<u8>, Option<RgbTile>, bool)>> {
    let mode = if decode {
        TileDecodeMode::DecodeOwned
    } else {
        TileDecodeMode::ValidateOnly
    };
    let res = fetch_single_tile_record_ex(
        egress,
        cache,
        telemetry,
        job_telemetry,
        decode_sem,
        base_url_override,
        path,
        epoch,
        packed_date,
        is_default_layer,
        keystream,
        mode,
        false,
    )
    .await?;
    Ok(res.map(|(jpeg, rgb_opt, from_cache)| {
        let owned = rgb_opt.map(|d| match d {
            DecodedRgb::Owned(t) => t,
            DecodedRgb::Pooled(p) => p.into_rgb_tile(),
        });
        ((*jpeg).clone(), owned, from_cache)
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_single_tile_record_ex(
    egress: &Arc<EgressPool>,
    cache: &Arc<CacheManager>,
    telemetry: &Arc<EngineTelemetry>,
    job_telemetry: Option<&JobTelemetry>,
    decode_sem: &Arc<Semaphore>,
    base_url_override: Option<&str>,
    path: &str,
    epoch: u32,
    packed_date: Option<PackedDate>,
    is_default_layer: bool,
    keystream: &Arc<Keystream>,
    decode_mode: TileDecodeMode,
    prefer_fast: bool,
) -> Result<Option<(Arc<Vec<u8>>, Option<DecodedRgb>, bool)>> {
    let url = build_tile_url(
        base_url_override,
        path,
        epoch,
        packed_date,
        is_default_layer,
    );
    if cache.is_missing(&url).await {
        return Ok(None);
    }

    let cache_date = if is_default_layer {
        0
    } else {
        packed_date
            .ok_or_else(|| GehiError::invalid_input("Missing packed_date for historical tile"))?
            .0
    };

    let did_http = Arc::new(AtomicBool::new(false));
    let did_http_loader = Arc::clone(&did_http);
    let http_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let http_bytes_loader = Arc::clone(&http_bytes);
    let decoded_slot: Arc<Mutex<Option<DecodedRgb>>> = Arc::new(Mutex::new(None));
    let decoded_slot_loader = Arc::clone(&decoded_slot);

    let egress_c = Arc::clone(egress);
    let cache_c = Arc::clone(cache);
    let telemetry_c = Arc::clone(telemetry);
    let decode_sem_c = Arc::clone(decode_sem);
    let ks_c = Arc::clone(keystream);
    let url_loader = url.clone();
    let mode_loader = decode_mode.clone();

    let load_res = cache
        .get_or_load_tile(path, epoch, cache_date, is_default_layer, move || async move {
            did_http_loader.store(true, Ordering::Relaxed);
            telemetry_c
                .tile_requests_http
                .fetch_add(1, Ordering::Relaxed);

            let outcome = if prefer_fast {
                egress_c.fetch_bytes_prefer_fast(&url_loader, None, true).await?
            } else {
                egress_c.fetch_bytes(&url_loader, None, true).await?
            };

            match outcome {
                FetchOutcome::NotFound => {
                    telemetry_c.tile_not_found.fetch_add(1, Ordering::Relaxed);
                    cache_c.mark_missing(&url_loader).await;
                    Err(GehiError::no_data(format!(
                        "Tile not found: {url_loader}"
                    )))
                }
                FetchOutcome::NotModified => Err(GehiError::protocol(format!(
                    "Unexpected 304 Not Modified for tile {url_loader}"
                ))),
                FetchOutcome::Bytes { data, .. } => {
                    let data_len = data.len() as u64;
                    http_bytes_loader.store(data_len, Ordering::Relaxed);
                    telemetry_c
                        .tile_bytes_downloaded
                        .fetch_add(data_len, Ordering::Relaxed);

                    let decode_res = match mode_loader {
                        TileDecodeMode::HeaderOnly => {
                            // Zero-decode fast path for raw-JPEG pass-through: XOR decrypt and
                            // validate SOI/EOI/SOF 256x256 header inline without pixel decoding.
                            let mut buf = data.to_vec();
                            ks_c.decrypt_in_place(&mut buf);
                            match inspect_jpeg_header(&buf) {
                                Ok(hdr)
                                    if usize::from(hdr.width) == TILE_SIZE
                                        && usize::from(hdr.height) == TILE_SIZE =>
                                {
                                    Ok((buf, None))
                                }
                                Ok(hdr) => Err(GehiError::protocol(format!(
                                    "Unexpected Keyhole JPEG dimensions: got {}x{}, expected {TILE_SIZE}x{TILE_SIZE}",
                                    hdr.width, hdr.height
                                ))),
                                Err(err) => Err(err),
                            }
                        }
                        TileDecodeMode::ValidateOnly => {
                            let _decode_permit = decode_sem_c
                                .acquire()
                                .await
                                .map_err(|_| GehiError::cancelled("JPEG decode semaphore closed"))?;
                            tokio::task::spawn_blocking(move || {
                                let mut buf = data.to_vec();
                                ks_c.decrypt_in_place(&mut buf);
                                let _ = validate_and_decode_jpeg(&buf)?;
                                Ok::<(Vec<u8>, Option<DecodedRgb>), GehiError>((buf, None))
                            })
                            .await
                            .map_err(|e| GehiError::io(format!("JPEG decode worker failed: {e}")))?
                        }
                        TileDecodeMode::DecodeOwned => {
                            let _decode_permit = decode_sem_c
                                .acquire()
                                .await
                                .map_err(|_| GehiError::cancelled("JPEG decode semaphore closed"))?;
                            tokio::task::spawn_blocking(move || {
                                let mut buf = data.to_vec();
                                ks_c.decrypt_in_place(&mut buf);
                                let rgb = validate_and_decode_jpeg(&buf)?;
                                Ok::<(Vec<u8>, Option<DecodedRgb>), GehiError>((
                                    buf,
                                    Some(DecodedRgb::Owned(rgb)),
                                ))
                            })
                            .await
                            .map_err(|e| GehiError::io(format!("JPEG decode worker failed: {e}")))?
                        }
                        TileDecodeMode::DecodePooled(pool) => {
                            let _decode_permit = decode_sem_c
                                .acquire()
                                .await
                                .map_err(|_| GehiError::cancelled("JPEG decode semaphore closed"))?;
                            tokio::task::spawn_blocking(move || {
                                let mut buf = data.to_vec();
                                ks_c.decrypt_in_place(&mut buf);
                                let pooled = validate_and_decode_jpeg_pooled(&buf, &pool)?;
                                Ok::<(Vec<u8>, Option<DecodedRgb>), GehiError>((
                                    buf,
                                    Some(DecodedRgb::Pooled(pooled)),
                                ))
                            })
                            .await
                            .map_err(|e| GehiError::io(format!("JPEG decode worker failed: {e}")))?
                        }
                    };

                    let (buf, decoded_opt) = match decode_res {
                        Ok(pair) => pair,
                        Err(err) => {
                            telemetry_c
                                .tile_invalid_jpeg
                                .fetch_add(1, Ordering::Relaxed);
                            return Err(err);
                        }
                    };

                    if let Some(decoded) = decoded_opt {
                        let mut slot = decoded_slot_loader
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        *slot = Some(decoded);
                    }

                    Ok(buf)
                }
            }
        })
        .await;

    let arc_bytes = match load_res {
        Ok(b) => b,
        Err(err) if err.code == ErrorCode::NoData => return Ok(None),
        Err(err) => return Err(err),
    };

    let from_cache = !did_http.load(Ordering::Relaxed);
    if from_cache {
        telemetry.tile_cache_hits.fetch_add(1, Ordering::Relaxed);
        if let Some(jt) = job_telemetry {
            jt.record_cache_hit();
        }
    } else if let Some(jt) = job_telemetry {
        jt.record_http(http_bytes.load(Ordering::Relaxed));
    }

    let rgb_opt = match decode_mode {
        TileDecodeMode::ValidateOnly | TileDecodeMode::HeaderOnly => None,
        TileDecodeMode::DecodeOwned => {
            let taken = decoded_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            match taken {
                Some(rgb) => Some(rgb),
                None => {
                    let _decode_permit = decode_sem
                        .acquire()
                        .await
                        .map_err(|_| GehiError::cancelled("JPEG decode semaphore closed"))?;
                    let bytes_for_decode = Arc::clone(&arc_bytes);
                    let rgb = tokio::task::spawn_blocking(move || {
                        validate_and_decode_jpeg(&bytes_for_decode)
                    })
                    .await
                    .map_err(|e| GehiError::io(format!("JPEG decode worker failed: {e}")))??;
                    Some(DecodedRgb::Owned(rgb))
                }
            }
        }
        TileDecodeMode::DecodePooled(pool) => {
            let taken = decoded_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            match taken {
                Some(rgb) => Some(rgb),
                None => {
                    let _decode_permit = decode_sem
                        .acquire()
                        .await
                        .map_err(|_| GehiError::cancelled("JPEG decode semaphore closed"))?;
                    let bytes_for_decode = Arc::clone(&arc_bytes);
                    let pooled = tokio::task::spawn_blocking(move || {
                        validate_and_decode_jpeg_pooled(&bytes_for_decode, &pool)
                    })
                    .await
                    .map_err(|e| GehiError::io(format!("JPEG decode worker failed: {e}")))??;
                    Some(DecodedRgb::Pooled(pooled))
                }
            }
        }
    };

    Ok(Some((arc_bytes, rgb_opt, from_cache)))
}

// ---------------------------------------------------------------------------
// Date Selection & Pure Utility Helpers
// ---------------------------------------------------------------------------

/// Selects and ranks candidate `DatedTileRecord`s matching `target_date`, `policy`, and
/// optional `max_date_diff_days` (ordered best-first).
pub fn select_date_candidates(
    dated_tiles: &[DatedTileRecord],
    target_date: Option<PackedDate>,
    policy: DateMatchPolicy,
    max_date_diff_days: Option<u32>,
) -> Vec<DatedTileRecord> {
    if dated_tiles.is_empty() {
        return Vec::new();
    }

    let Some(target) = target_date else {
        let mut all = dated_tiles.to_vec();
        all.sort_by_key(|a| std::cmp::Reverse(a.packed_date));
        return all;
    };

    let max_days = max_date_diff_days.map(i64::from);

    match policy {
        DateMatchPolicy::Exact => dated_tiles
            .iter()
            .filter(|r| r.packed_date == target)
            .cloned()
            .collect(),
        DateMatchPolicy::OnOrBefore => {
            let mut matched: Vec<DatedTileRecord> = dated_tiles
                .iter()
                .filter(|r| {
                    if r.packed_date > target {
                        return false;
                    }
                    if let Some(limit) = max_days {
                        return signed_days_diff(target, r.packed_date).abs() <= limit;
                    }
                    true
                })
                .cloned()
                .collect();
            matched.sort_by_key(|a| std::cmp::Reverse(a.packed_date));
            matched
        }
        DateMatchPolicy::OnOrAfter => {
            let mut matched: Vec<DatedTileRecord> = dated_tiles
                .iter()
                .filter(|r| {
                    if r.packed_date < target {
                        return false;
                    }
                    if let Some(limit) = max_days {
                        return signed_days_diff(r.packed_date, target).abs() <= limit;
                    }
                    true
                })
                .cloned()
                .collect();
            matched.sort_by_key(|a| a.packed_date);
            matched
        }
        DateMatchPolicy::Closest => {
            let mut scored: Vec<(i64, bool, DatedTileRecord)> = dated_tiles
                .iter()
                .filter_map(|r| {
                    let diff = signed_days_diff(r.packed_date, target).abs();
                    if let Some(limit) = max_days
                        && diff > limit
                    {
                        return None;
                    }
                    let is_after = r.packed_date > target;
                    Some((diff, is_after, r.clone()))
                })
                .collect();
            scored.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| b.2.packed_date.cmp(&a.2.packed_date))
            });
            scored.into_iter().map(|(_, _, r)| r).collect()
        }
    }
}

pub(crate) fn signed_days_diff(a: PackedDate, b: PackedDate) -> i64 {
    match (a.to_naive_date(), b.to_naive_date()) {
        (Some(na), Some(nb)) => (na - nb).num_days(),
        _ => i64::from(a.0) - i64::from(b.0),
    }
}

pub(crate) fn date_in_range(
    d: PackedDate,
    start: Option<PackedDate>,
    end: Option<PackedDate>,
) -> bool {
    if let Some(s) = start
        && d < s
    {
        return false;
    }
    if let Some(e) = end
        && d > e
    {
        return false;
    }
    true
}

/// Single canonical helper for constructing Keyhole imagery tile URLs.
pub(crate) fn build_tile_url(
    base_url_override: Option<&str>,
    path: &str,
    epoch: u32,
    packed_date: Option<PackedDate>,
    is_default_layer: bool,
) -> String {
    match base_url_override {
        Some(base) => {
            let base = base.trim_end_matches('/');
            if is_default_layer {
                format!("{base}/flatfile?f1-{path}-i.{epoch}")
            } else {
                let hex = packed_date.map(PackedDate::to_hex).unwrap_or_default();
                format!("{base}/flatfile?db=tm&f1-{path}-i.{epoch}-{hex}")
            }
        }
        None => {
            if is_default_layer {
                format!("https://kh.google.com/flatfile?f1-{path}-i.{epoch}")
            } else {
                let hex = packed_date.map(PackedDate::to_hex).unwrap_or_default();
                format!("https://khmdb.google.com/flatfile?db=tm&f1-{path}-i.{epoch}-{hex}")
            }
        }
    }
}

pub(crate) fn source_fetch_key(got_path: &str, candidates: &[DatedTileRecord]) -> String {
    let mut key = String::with_capacity(got_path.len() + candidates.len() * 16);
    key.push_str(got_path);
    for c in candidates {
        use std::fmt::Write;
        let _ = write!(
            &mut key,
            "|{}:{}:{:x}:{}",
            c.epoch,
            c.provider,
            c.packed_date.0,
            u8::from(c.is_default_layer)
        );
    }
    key
}

pub(crate) fn compute_recommended_zoom(aoi: &Aoi, current_zoom: u8, max_tiles: usize) -> u8 {
    for z in (0..=current_zoom).rev() {
        if let Ok(count) = aoi.bbox_tile_count(z)
            && count <= max_tiles as u64
        {
            return z;
        }
    }
    0
}

pub(crate) fn validate_fallback_levels(fallback_levels: u8) -> Result<()> {
    if fallback_levels > 8 {
        return Err(GehiError::invalid_input(format!(
            "fallback_levels ({fallback_levels}) cannot exceed 8 (256 / 2^8 = 1px minimum sub-quadrant)"
        )));
    }
    Ok(())
}

pub(crate) fn check_cancelled(cancel: Option<&Arc<AtomicBool>>) -> Result<()> {
    if is_cancelled(cancel) {
        Err(GehiError::cancelled("Operation cancelled by caller"))
    } else {
        Ok(())
    }
}

pub(crate) fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}
