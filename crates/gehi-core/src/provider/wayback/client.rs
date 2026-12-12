use super::{
    MAX_AOI_SAMPLE_TILES, MAX_CONCURRENT_TILEMAP_PROBES, PARALLEL_SKIP_CHAIN_MAX_SEGMENTS,
    PARALLEL_SKIP_CHAIN_MIN_RELEASES, WAYBACK_CONFIG_CACHE_KEY, WAYBACK_CONFIG_URL,
    WAYBACK_TILEMAP_BASE_URL, WaybackDateCoverage, WaybackRelease, WaybackTile, aoi_to_xyz_tiles,
    lon_lat_to_xyz,
};
use crate::cache::CacheManager;
use crate::egress::{EgressPool, FetchOutcome};
use crate::error::{GehiError, Result};
use crate::raster::validate_jpeg_bytes;
use crate::tile::{Aoi, PackedDate};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

#[derive(Debug, Deserialize)]
struct RawWaybackEntry {
    #[serde(rename = "itemTitle")]
    item_title: String,
    #[serde(rename = "itemURL")]
    item_url: String,
    #[serde(rename = "metadataLayerUrl", default)]
    metadata_layer_url: Option<String>,
}

/// Normalizes `http://` Esri Wayback URLs to `https://` to avoid HTTP 301 redirects
/// (which `EgressPool` rejects when redirects are disabled), while preserving local loopback
/// `http://127.0.0.1`, `http://localhost`, and `http://[::1]` URLs for mock tests.
fn normalize_wayback_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        let rest = &trimmed[7..];
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let authority_lower = authority.to_ascii_lowercase();
        let is_local = authority_lower == "localhost"
            || authority_lower.starts_with("localhost:")
            || authority_lower == "127.0.0.1"
            || authority_lower.starts_with("127.0.0.1:")
            || authority_lower == "[::1]"
            || authority_lower.starts_with("[::1]:");
        if is_local {
            trimmed.to_string()
        } else {
            format!("https://{rest}")
        }
    } else {
        trimmed.to_string()
    }
}

/// Parses Esri's `waybackconfig.json` payload into a descending-sorted `Vec<WaybackRelease>`.
pub fn parse_wayback_config_json(bytes: &[u8]) -> Result<Vec<WaybackRelease>> {
    let raw_map: HashMap<String, RawWaybackEntry> = serde_json::from_slice(bytes).map_err(|e| {
        GehiError::protocol(format!("Failed to parse Esri waybackconfig.json: {e}"))
    })?;

    let mut releases = Vec::with_capacity(raw_map.len());
    for (key, entry) in raw_map {
        let release_num: u32 = match key.parse() {
            Ok(n) if n > 0 => n,
            _ => continue,
        };
        let release_date = match extract_release_date(&entry.item_title) {
            Some(d) => d,
            None => continue,
        };
        let item_url = normalize_wayback_url(&entry.item_url);
        if item_url.is_empty() {
            continue;
        }
        let metadata_url = entry
            .metadata_layer_url
            .map(|s| normalize_wayback_url(&s))
            .filter(|s| !s.is_empty());

        releases.push(WaybackRelease {
            release_num,
            release_date,
            item_title: entry.item_title,
            tile_url_template: item_url,
            metadata_url,
        });
    }

    if releases.is_empty() {
        return Err(GehiError::protocol(
            "Esri waybackconfig.json contained no valid Wayback releases",
        ));
    }

    // Sort newest first (descending by release_date, then release_num).
    releases.sort_by(|a, b| {
        b.release_date
            .cmp(&a.release_date)
            .then_with(|| b.release_num.cmp(&a.release_num))
    });

    Ok(releases)
}

fn extract_release_date(title: &str) -> Option<PackedDate> {
    let start = title.find("(Wayback ")? + "(Wayback ".len();
    let rest = &title[start..];
    let end = rest.find(')')?;
    let date_str = rest[..end].trim();
    PackedDate::parse_iso(date_str).ok()
}

#[derive(Debug, Deserialize)]
struct TilemapResponse {
    #[serde(default)]
    data: Vec<u8>,
    #[serde(default)]
    select: Vec<u32>,
}

fn eval_tilemap_step(
    index_by_num: &HashMap<u32, usize>,
    idx: usize,
    resp: &TilemapResponse,
) -> (Option<usize>, usize) {
    let has_tile = resp.data.first().copied().unwrap_or(0) == 1;
    if let Some(sel_num) = resp.select.first().copied() {
        let sel_idx_opt = index_by_num.get(&sel_num).copied();
        let discovered = if has_tile { sel_idx_opt } else { None };
        let next_idx = match sel_idx_opt {
            Some(sel_idx) if sel_idx >= idx => sel_idx + 1,
            _ => idx + 1,
        };
        (discovered, next_idx)
    } else {
        let discovered = if has_tile { Some(idx) } else { None };
        (discovered, idx + 1)
    }
}

/// Esri World Imagery Wayback client reusing `gehi-core`'s [`EgressPool`] and [`CacheManager`].
#[derive(Clone)]
pub struct WaybackClient {
    egress: Arc<EgressPool>,
    cache: Arc<CacheManager>,
    config_url: String,
    tilemap_base_url: String,
}

impl WaybackClient {
    /// Creates a production `WaybackClient` targeting the official Esri Wayback endpoints.
    pub fn new(egress: Arc<EgressPool>, cache: Arc<CacheManager>) -> Self {
        Self {
            egress,
            cache,
            config_url: WAYBACK_CONFIG_URL.to_string(),
            tilemap_base_url: WAYBACK_TILEMAP_BASE_URL.to_string(),
        }
    }

    /// Creates a `WaybackClient` with custom config and tilemap base URLs (for local mock testing).
    pub fn with_base_urls(
        egress: Arc<EgressPool>,
        cache: Arc<CacheManager>,
        config_url: impl Into<String>,
        tilemap_base_url: impl Into<String>,
    ) -> Self {
        Self {
            egress,
            cache,
            config_url: config_url.into(),
            tilemap_base_url: tilemap_base_url.into().trim_end_matches('/').to_string(),
        }
    }

    /// Fetches and parses Esri's `waybackconfig.json` release catalog.
    ///
    /// Caches the raw catalog in L1/L2 (`meta.sqlite`) under key `wayback:config` unless
    /// `force_refresh` is `true`.
    pub async fn fetch_releases(&self, force_refresh: bool) -> Result<Vec<WaybackRelease>> {
        if !force_refresh
            && let Some(cached) = self.cache.get_packet(WAYBACK_CONFIG_CACHE_KEY, 0).await?
            && let Ok(releases) = parse_wayback_config_json(&cached)
        {
            return Ok(releases);
        }

        let raw_bytes = match self
            .egress
            .fetch_bytes(&self.config_url, None, false)
            .await?
        {
            FetchOutcome::Bytes { data, .. } => data.to_vec(),
            FetchOutcome::NotFound => {
                return Err(GehiError::no_data(format!(
                    "Wayback catalog not found at {}",
                    self.config_url
                )));
            }
            FetchOutcome::NotModified => {
                if let Some(cached) = self.cache.get_packet(WAYBACK_CONFIG_CACHE_KEY, 0).await? {
                    return parse_wayback_config_json(&cached);
                }
                return Err(GehiError::protocol(
                    "Received HTTP 304 Not Modified for waybackconfig.json without cached entry",
                ));
            }
        };

        let releases = parse_wayback_config_json(&raw_bytes)?;
        self.cache
            .put_packet(WAYBACK_CONFIG_CACHE_KEY, 0, raw_bytes)
            .await?;

        Ok(releases)
    }

    /// Queries Esri's `tilemap` release-chain change-detection API for `(lon, lat)` at zoom `z`,
    /// returning **only** the Wayback releases where imagery actually changed at that tile.
    pub async fn query_local_changes(
        &self,
        lon: f64,
        lat: f64,
        z: u8,
    ) -> Result<Vec<WaybackRelease>> {
        let tile = lon_lat_to_xyz(lon, lat, z)?;
        let releases = self.fetch_releases(false).await?;
        self.query_local_changes_for_tile(&releases, tile).await
    }

    /// Runs Esri's `tilemap` skip-chain walk for a single `WaybackTile`.
    ///
    /// For catalogs with `>= 9` releases, uses a two-round **Parallel Speculative Segment
    /// Skip-Chain** (probing evenly spaced anchors concurrently, then walking the remaining
    /// disjoint segments concurrently) while guaranteeing zero missed change points.
    pub async fn query_local_changes_for_tile(
        &self,
        releases: &[WaybackRelease],
        tile: WaybackTile,
    ) -> Result<Vec<WaybackRelease>> {
        let n = releases.len();
        if n == 0 {
            return Ok(Vec::new());
        }

        let index_by_num: Arc<HashMap<u32, usize>> = Arc::new(
            releases
                .iter()
                .enumerate()
                .map(|(i, r)| (r.release_num, i))
                .collect(),
        );

        let mut discovered_indices = Vec::new();

        if n < PARALLEL_SKIP_CHAIN_MIN_RELEASES {
            discovered_indices = self
                .walk_tilemap_segment(releases, &index_by_num, tile, 0, n)
                .await?;
        } else {
            let num_anchors = (n / 4).clamp(2, PARALLEL_SKIP_CHAIN_MAX_SEGMENTS);
            let anchors: Vec<usize> = (0..num_anchors).map(|i| i * n / num_anchors).collect();

            // Round 1: Probe all evenly spaced anchors concurrently.
            let mut anchor_set = tokio::task::JoinSet::new();
            for (slot, &anchor_idx) in anchors.iter().enumerate() {
                let client = self.clone();
                let release_num = releases[anchor_idx].release_num;
                anchor_set.spawn(async move {
                    let resp = client.fetch_tilemap_entry(release_num, tile).await?;
                    Ok::<(usize, usize, TilemapResponse), GehiError>((slot, anchor_idx, resp))
                });
            }

            let mut anchor_next = vec![0usize; num_anchors];
            while let Some(joined) = anchor_set.join_next().await {
                let (slot, anchor_idx, resp) = joined.map_err(|e| {
                    GehiError::io(format!("Wayback anchor probe task panicked: {e}"))
                })??;
                let (found, next_idx) = eval_tilemap_step(&index_by_num, anchor_idx, &resp);
                if let Some(d_idx) = found {
                    discovered_indices.push(d_idx);
                }
                anchor_next[slot] = next_idx;
            }

            // Partition remaining unexplored indices into disjoint half-open segments
            // `[seg_start, seg_end)`, skipping any segment already covered by an earlier jump.
            let mut segments = Vec::new();
            let mut max_covered = 0usize;
            for slot in 0..num_anchors {
                let seg_end = if slot + 1 < num_anchors {
                    anchors[slot + 1]
                } else {
                    n
                };
                let next_idx = anchor_next[slot];
                let seg_start = next_idx.max(max_covered);
                max_covered = max_covered.max(next_idx);
                if seg_start < seg_end {
                    segments.push((seg_start, seg_end));
                }
            }

            // Round 2: Walk all non-empty segments concurrently.
            if !segments.is_empty() {
                let shared_releases: Arc<[WaybackRelease]> = Arc::from(releases);
                let mut seg_set = tokio::task::JoinSet::new();
                for (seg_start, seg_end) in segments {
                    let client = self.clone();
                    let rels = Arc::clone(&shared_releases);
                    let idx_map = Arc::clone(&index_by_num);
                    seg_set.spawn(async move {
                        client
                            .walk_tilemap_segment(&rels, &idx_map, tile, seg_start, seg_end)
                            .await
                    });
                }

                while let Some(joined) = seg_set.join_next().await {
                    let seg_found = joined.map_err(|e| {
                        GehiError::io(format!("Wayback segment probe task panicked: {e}"))
                    })??;
                    discovered_indices.extend(seg_found);
                }
            }
        }

        let mut seen = HashSet::with_capacity(discovered_indices.len());
        let mut changed = Vec::with_capacity(discovered_indices.len());
        for idx in discovered_indices {
            let rel = &releases[idx];
            if seen.insert(rel.release_num) {
                changed.push(rel.clone());
            }
        }

        changed.sort_by(|a, b| {
            b.release_date
                .cmp(&a.release_date)
                .then_with(|| b.release_num.cmp(&a.release_num))
        });

        Ok(changed)
    }

    async fn walk_tilemap_segment(
        &self,
        releases: &[WaybackRelease],
        index_by_num: &HashMap<u32, usize>,
        tile: WaybackTile,
        seg_start: usize,
        seg_end: usize,
    ) -> Result<Vec<usize>> {
        let mut discovered = Vec::new();
        let mut idx = seg_start;
        while idx < seg_end {
            let cur = &releases[idx];
            let resp = self.fetch_tilemap_entry(cur.release_num, tile).await?;
            let (found, next_idx) = eval_tilemap_step(index_by_num, idx, &resp);
            if let Some(d_idx) = found {
                discovered.push(d_idx);
            }
            idx = next_idx;
        }
        Ok(discovered)
    }

    async fn fetch_tilemap_entry(
        &self,
        release_num: u32,
        tile: WaybackTile,
    ) -> Result<TilemapResponse> {
        let cache_key = format!(
            "wayback:tilemap:{release_num}/{}/{}/{}",
            tile.z, tile.y, tile.x
        );
        let url = format!(
            "{}/{release_num}/{}/{}/{}",
            self.tilemap_base_url, tile.z, tile.y, tile.x
        );

        let egress = Arc::clone(&self.egress);
        let raw = self
            .cache
            .get_or_load_packet(&cache_key, 0, move || async move {
                match egress.fetch_bytes(&url, None, false).await? {
                    FetchOutcome::Bytes { data, .. } => Ok(data.to_vec()),
                    FetchOutcome::NotFound => Ok(br#"{"data":[0]}"#.to_vec()),
                    FetchOutcome::NotModified => Ok(br#"{"data":[0]}"#.to_vec()),
                }
            })
            .await?;

        serde_json::from_slice(&raw).map_err(|e| {
            GehiError::protocol(format!(
                "Failed to parse Esri tilemap JSON for release {release_num} tile ({}/{}/{}): {e}",
                tile.z, tile.x, tile.y
            ))
        })
    }

    /// Evaluates Wayback release availability across an AOI at zoom `z` using deduplicated
    /// `tilemap` change-detection probes over representative AOI tiles.
    pub async fn query_aoi_availability(
        &self,
        aoi: &Aoi,
        z: u8,
        date_from: Option<PackedDate>,
        date_to: Option<PackedDate>,
    ) -> Result<Vec<WaybackDateCoverage>> {
        if let (Some(from), Some(to)) = (date_from, date_to)
            && from > to
        {
            return Err(GehiError::invalid_input(format!(
                "date_from ({from}) cannot be after date_to ({to})"
            )));
        }

        let all_tiles = aoi_to_xyz_tiles(aoi, z)?;
        if all_tiles.is_empty() {
            return Ok(Vec::new());
        }

        let sampled_tiles = select_representative_tiles(&all_tiles, MAX_AOI_SAMPLE_TILES);
        let sampled_count = sampled_tiles.len();
        let releases = Arc::new(self.fetch_releases(false).await?);

        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TILEMAP_PROBES));
        let mut tasks = Vec::with_capacity(sampled_count);

        for tile in sampled_tiles {
            let sem = Arc::clone(&sem);
            let releases = Arc::clone(&releases);
            let egress = Arc::clone(&self.egress);
            let cache = Arc::clone(&self.cache);
            let config_url = self.config_url.clone();
            let tilemap_base_url = self.tilemap_base_url.clone();

            tasks.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.map_err(|_| {
                    GehiError::cancelled("Wayback availability probe semaphore closed")
                })?;
                let client = WaybackClient {
                    egress,
                    cache,
                    config_url,
                    tilemap_base_url,
                };
                client.query_local_changes_for_tile(&releases, tile).await
            }));
        }

        // Aggregate: release_num -> (WaybackRelease, changed_tile_count)
        let mut counts: BTreeMap<u32, (WaybackRelease, usize)> = BTreeMap::new();
        for task in tasks {
            let changed_releases = task
                .await
                .map_err(|e| GehiError::io(format!("Wayback probe task panicked: {e}")))??;
            for rel in changed_releases {
                let entry = counts
                    .entry(rel.release_num)
                    .or_insert_with(|| (rel, 0usize));
                entry.1 += 1;
            }
        }

        let mut results: Vec<WaybackDateCoverage> = counts
            .into_values()
            .filter(|(rel, _)| {
                if let Some(from) = date_from
                    && rel.release_date < from
                {
                    return false;
                }
                if let Some(to) = date_to
                    && rel.release_date > to
                {
                    return false;
                }
                true
            })
            .map(|(rel, changed_tiles)| WaybackDateCoverage {
                release_num: rel.release_num,
                release_date: rel.release_date,
                item_title: rel.item_title,
                sampled_tiles: sampled_count,
                changed_tiles,
                coverage_ratio: (changed_tiles as f64) / (sampled_count as f64),
            })
            .collect();

        results.sort_by(|a, b| {
            b.release_date
                .cmp(&a.release_date)
                .then_with(|| b.release_num.cmp(&a.release_num))
        });

        Ok(results)
    }

    /// Fetches a Wayback JPEG tile through [`EgressPool`] with L1/L3 caching keyed by
    /// `wayback:{release_num}/{z}/{x}/{y}` and strict JPEG validation.
    pub async fn fetch_tile_jpeg(
        &self,
        release: &WaybackRelease,
        tile: WaybackTile,
    ) -> Result<Vec<u8>> {
        let url = release.tile_url(tile);
        if self.cache.is_missing(&url).await {
            return Err(GehiError::no_data(format!(
                "Wayback tile ({}/{}/{}) for release {} is cached as 404 Not Found",
                tile.z, tile.x, tile.y, release.release_num
            )));
        }

        let cache_key = format!(
            "wayback:{}/{}/{}/{}",
            release.release_num, tile.z, tile.x, tile.y
        );
        let egress = Arc::clone(&self.egress);
        let cache = Arc::clone(&self.cache);
        let url_for_fetch = url.clone();

        let bytes = self
            .cache
            .get_or_load_tile(
                &cache_key,
                release.release_num,
                release.release_date.0,
                false,
                move || async move {
                    match egress.fetch_bytes(&url_for_fetch, None, true).await? {
                        FetchOutcome::Bytes { data, .. } => {
                            let valid = validate_jpeg_bytes(&data)?;
                            Ok(valid.to_vec())
                        }
                        FetchOutcome::NotFound => {
                            cache.mark_missing(&url_for_fetch).await;
                            Err(GehiError::no_data(format!(
                                "Wayback tile not found (HTTP 404): {url_for_fetch}"
                            )))
                        }
                        FetchOutcome::NotModified => Err(GehiError::protocol(format!(
                            "Unexpected HTTP 304 Not Modified for uncached tile: {url_for_fetch}"
                        ))),
                    }
                },
            )
            .await?;

        Ok((*bytes).clone())
    }

    /// Concurrently fetches raw validated JPEG bytes for `tiles` from `release`, bounded by the
    /// egress pool concurrency limit and preserving the input ordering.
    ///
    /// When `best_effort` is `true`, individual tile fetch failures (e.g. HTTP 404) are skipped;
    /// when `false`, the first error aborts remaining in-flight tasks and is returned.
    pub async fn fetch_tiles_concurrent(
        &self,
        release: &WaybackRelease,
        tiles: &[WaybackTile],
        best_effort: bool,
    ) -> Result<Vec<(WaybackTile, Vec<u8>)>> {
        if tiles.is_empty() {
            return Ok(Vec::new());
        }

        let max_inflight = self.egress.total_max_concurrency().clamp(1, 64);
        let sem = Arc::new(Semaphore::new(max_inflight));
        let mut join_set = JoinSet::new();

        for (idx, &tile) in tiles.iter().enumerate() {
            let permit = Arc::clone(&sem)
                .acquire_owned()
                .await
                .map_err(|_| GehiError::cancelled("Wayback tile fetch semaphore closed"))?;
            let client = WaybackClient {
                egress: Arc::clone(&self.egress),
                cache: Arc::clone(&self.cache),
                config_url: self.config_url.clone(),
                tilemap_base_url: self.tilemap_base_url.clone(),
            };
            let rel = release.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let res = client.fetch_tile_jpeg(&rel, tile).await;
                (idx, tile, res)
            });
        }

        let mut ordered: Vec<Option<(WaybackTile, Vec<u8>)>> = vec![None; tiles.len()];
        while let Some(joined) = join_set.join_next().await {
            let (idx, tile, res) = joined.map_err(|e| {
                GehiError::io(format!(
                    "Wayback tile fetch task panicked or cancelled: {e}"
                ))
            })?;
            match res {
                Ok(bytes) => {
                    ordered[idx] = Some((tile, bytes));
                }
                Err(_) if best_effort => {}
                Err(err) => {
                    join_set.abort_all();
                    return Err(err);
                }
            }
        }

        Ok(ordered.into_iter().flatten().collect())
    }

    /// Checks whether a Wayback tile is already present in L1 or L3 cache (zero network I/O).
    pub async fn is_tile_cached(&self, release: &WaybackRelease, tile: WaybackTile) -> bool {
        let cache_key = format!(
            "wayback:{}/{}/{}/{}",
            release.release_num, tile.z, tile.x, tile.y
        );
        self.cache
            .has_tile(
                &cache_key,
                release.release_num,
                release.release_date.0,
                false,
            )
            .await
            .unwrap_or(false)
    }

    /// Concurrently fetches a globally deduplicated set of `(release, tile)` pairs across a batch
    /// of Wayback tasks, returning a shared map keyed by `(release_num, WaybackTile)`.
    pub async fn fetch_unique_tiles_map(
        &self,
        requests: &[(WaybackRelease, WaybackTile)],
        best_effort: bool,
    ) -> Result<HashMap<(u32, WaybackTile), Arc<Vec<u8>>>> {
        let mut unique: Vec<(WaybackRelease, WaybackTile)> = Vec::new();
        let mut seen: HashSet<(u32, WaybackTile)> = HashSet::with_capacity(requests.len());
        for (rel, tile) in requests {
            if seen.insert((rel.release_num, *tile)) {
                unique.push((rel.clone(), *tile));
            }
        }
        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        let max_inflight = self.egress.total_max_concurrency().clamp(1, 64);
        let sem = Arc::new(Semaphore::new(max_inflight));
        let mut join_set = JoinSet::new();

        for (rel, tile) in unique {
            let permit = Arc::clone(&sem)
                .acquire_owned()
                .await
                .map_err(|_| GehiError::cancelled("Wayback batch prefetch semaphore closed"))?;
            let client = self.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let res = client.fetch_tile_jpeg(&rel, tile).await;
                (rel.release_num, tile, res)
            });
        }

        let mut map: HashMap<(u32, WaybackTile), Arc<Vec<u8>>> = HashMap::with_capacity(seen.len());
        while let Some(joined) = join_set.join_next().await {
            let (rel_num, tile, res) = joined
                .map_err(|e| GehiError::io(format!("Wayback batch prefetch task panicked: {e}")))?;
            match res {
                Ok(bytes) => {
                    map.insert((rel_num, tile), Arc::new(bytes));
                }
                Err(_) if best_effort => {}
                Err(err) => {
                    join_set.abort_all();
                    return Err(err);
                }
            }
        }

        Ok(map)
    }
}

fn select_representative_tiles(tiles: &[WaybackTile], max_samples: usize) -> Vec<WaybackTile> {
    if tiles.len() <= max_samples {
        return tiles.to_vec();
    }

    let mut picked = Vec::with_capacity(max_samples);
    let mut seen = HashSet::with_capacity(max_samples);

    let step = (tiles.len() - 1) as f64 / (max_samples - 1) as f64;
    for i in 0..max_samples {
        let idx = ((i as f64) * step).round() as usize;
        let tile = tiles[idx.min(tiles.len() - 1)];
        if seen.insert(tile) {
            picked.push(tile);
        }
    }
    picked
}
