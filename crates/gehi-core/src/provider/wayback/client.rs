use super::{
    ARCGIS_BUNDLE_SIZE, MAX_AOI_SAMPLE_TILES, MAX_AOI_TILEMAP_BLOCKS,
    MAX_CONCURRENT_TILEMAP_PROBES, MAX_TILEMAP_BLOCK_DIM, PARALLEL_SKIP_CHAIN_MAX_SEGMENTS,
    PARALLEL_SKIP_CHAIN_MIN_RELEASES, WAYBACK_CONFIG_CACHE_KEY, WAYBACK_CONFIG_URL,
    WAYBACK_MAX_ZOOM, WAYBACK_TILEMAP_BASE_URL, WaybackDateCoverage, WaybackPointMetadata,
    WaybackRelease, WaybackTile, aoi_to_xyz_tiles, lon_lat_to_xyz,
};
use crate::cache::CacheManager;
use crate::egress::{EgressPool, FetchOutcome};
use crate::error::{GehiError, Result};
use crate::raster::validate_jpeg_bytes;
use crate::tile::{Aoi, PackedDate};
use chrono::TimeZone;
use dashmap::DashMap;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const MAX_CANONICAL_RELEASE_ENTRIES: usize = 65_536;
const METADATA_QUERY_TIMEOUT: Duration = Duration::from_millis(3_500);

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
struct TilemapLocation {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize)]
struct TilemapResponse {
    #[serde(default)]
    location: Option<TilemapLocation>,
    #[serde(default)]
    data: Vec<u8>,
    #[serde(default)]
    select: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TilemapBlock {
    z: u8,
    top: u32,
    left: u32,
    width: u32,
    height: u32,
}

fn build_aoi_tilemap_blocks(tiles: &[WaybackTile]) -> Option<Vec<TilemapBlock>> {
    if tiles.len() <= 1 {
        return None;
    }
    let z = tiles[0].z;
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    let mut min_y = u32::MAX;
    let mut max_y = 0u32;
    for t in tiles {
        min_x = min_x.min(t.x);
        max_x = max_x.max(t.x);
        min_y = min_y.min(t.y);
        max_y = max_y.max(t.y);
    }

    // Partition `(min_x..=max_x, min_y..=max_y)` along 128×128 ArcGIS Compact Cache bundle seams
    // and `MAX_TILEMAP_BLOCK_DIM` (32) chunks so Esri never silently truncates a block.
    let mut y_spans: Vec<(u32, u32)> = Vec::new();
    let mut cy = min_y;
    while cy <= max_y {
        let bundle_end = ((cy / ARCGIS_BUNDLE_SIZE) + 1)
            .saturating_mul(ARCGIS_BUNDLE_SIZE)
            .saturating_sub(1);
        let seg_end = max_y
            .min(bundle_end)
            .min(cy.saturating_add(MAX_TILEMAP_BLOCK_DIM - 1));
        y_spans.push((cy, seg_end - cy + 1));
        if seg_end == u32::MAX {
            break;
        }
        cy = seg_end + 1;
    }

    let mut x_spans: Vec<(u32, u32)> = Vec::new();
    let mut cx = min_x;
    while cx <= max_x {
        let bundle_end = ((cx / ARCGIS_BUNDLE_SIZE) + 1)
            .saturating_mul(ARCGIS_BUNDLE_SIZE)
            .saturating_sub(1);
        let seg_end = max_x
            .min(bundle_end)
            .min(cx.saturating_add(MAX_TILEMAP_BLOCK_DIM - 1));
        x_spans.push((cx, seg_end - cx + 1));
        if seg_end == u32::MAX {
            break;
        }
        cx = seg_end + 1;
    }

    let total_blocks = y_spans.len().saturating_mul(x_spans.len());
    if total_blocks == 0 || total_blocks > MAX_AOI_TILEMAP_BLOCKS {
        return None;
    }

    let mut blocks = Vec::with_capacity(total_blocks);
    for &(top, height) in &y_spans {
        for &(left, width) in &x_spans {
            blocks.push(TilemapBlock {
                z,
                top,
                left,
                width,
                height,
            });
        }
    }
    Some(blocks)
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

fn eval_tilemap_block_step(
    index_by_num: &HashMap<u32, usize>,
    idx: usize,
    release_num: u32,
    block: TilemapBlock,
    resp: &TilemapResponse,
    aoi_tiles: &HashSet<WaybackTile>,
    canonical_map: &DashMap<(u32, WaybackTile), u32>,
) -> (Vec<(usize, WaybackTile)>, usize) {
    let loc = match resp.location.as_ref() {
        Some(l) if l.width > 0 && l.height > 0 => l,
        _ => return (Vec::new(), idx + 1),
    };
    let w = loc.width as usize;
    let h = loc.height as usize;
    let expected = w.saturating_mul(h);
    if resp.data.len() < expected {
        return (Vec::new(), idx + 1);
    }

    let mut discovered = Vec::new();
    let mut earliest_sel_idx: Option<usize> = None;

    for dy in 0..loc.height {
        for dx in 0..loc.width {
            let tile = WaybackTile {
                z: block.z,
                x: loc.left.saturating_add(dx),
                y: loc.top.saturating_add(dy),
            };
            if !aoi_tiles.contains(&tile) {
                continue;
            }
            let flat = (dy as usize) * w + (dx as usize);
            let has_tile = resp.data.get(flat).copied().unwrap_or(0) == 1;
            if let Some(sel_num) = resp.select.get(flat).copied() {
                if has_tile
                    && sel_num != 0
                    && sel_num != release_num
                    && canonical_map.len() < MAX_CANONICAL_RELEASE_ENTRIES
                {
                    canonical_map.insert((release_num, tile), sel_num);
                }
                if let Some(&sel_idx) = index_by_num.get(&sel_num) {
                    if has_tile {
                        discovered.push((sel_idx, tile));
                    }
                    let clamped_sel = if sel_idx >= idx { sel_idx } else { idx };
                    earliest_sel_idx = Some(match earliest_sel_idx {
                        Some(cur) => cur.min(clamped_sel),
                        None => clamped_sel,
                    });
                } else {
                    earliest_sel_idx = Some(idx);
                }
            } else if has_tile {
                discovered.push((idx, tile));
                earliest_sel_idx = Some(idx);
            }
        }
    }

    let next_idx = match earliest_sel_idx {
        Some(min_sel) => min_sel + 1,
        None => usize::MAX, // Entire block has zero tile coverage at this and older releases.
    };
    (discovered, next_idx)
}

fn parse_esri_capture_date(attrs: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if let Some(raw_src_date) = attrs.get("SRC_DATE") {
        let digits = match raw_src_date {
            serde_json::Value::Number(n) => n.as_u64().map(|v| v.to_string()),
            serde_json::Value::String(s) => {
                let cleaned: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
                if cleaned.len() == 8 {
                    Some(cleaned)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(d) = digits
            && d.len() == 8
            && let (Ok(y), Ok(m), Ok(day)) = (
                d[0..4].parse::<u16>(),
                d[4..6].parse::<u8>(),
                d[6..8].parse::<u8>(),
            )
            && (1970..=2100).contains(&y)
            && (1..=12).contains(&m)
            && (1..=31).contains(&day)
        {
            return Some(format!("{y:04}-{m:02}-{day:02}"));
        }
    }
    if let Some(ms) = attrs.get("SRC_DATE2").and_then(|v| v.as_i64())
        && let chrono::LocalResult::Single(dt) = chrono::Utc.timestamp_millis_opt(ms)
    {
        return Some(dt.format("%Y-%m-%d").to_string());
    }
    None
}

fn parse_wayback_metadata_json(raw: &[u8]) -> Option<WaybackPointMetadata> {
    let doc: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let features = doc.get("features")?.as_array()?;
    let attrs = features.first()?.get("attributes")?.as_object()?;

    let capture_date = parse_esri_capture_date(attrs);
    let nice_desc = attrs
        .get("NICE_DESC")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let nice_name = attrs
        .get("NICE_NAME")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let src_desc = attrs
        .get("SRC_DESC")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut parts: Vec<&str> = Vec::new();
    if let Some(nd) = nice_desc {
        parts.push(nd);
    }
    if let Some(nn) = nice_name
        && !parts.iter().any(|p| p.eq_ignore_ascii_case(nn))
    {
        parts.push(nn);
    }
    let mut provider = if parts.is_empty() {
        None
    } else {
        Some(parts.join(" / "))
    };
    if let Some(sd) = src_desc {
        provider = Some(match provider {
            Some(base) => format!("{base} ({sd})"),
            None => sd.to_owned(),
        });
    }

    let resolution_m = attrs
        .get("SRC_RES")
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok()))
        .filter(|v| v.is_finite() && *v > 0.0);
    let accuracy_m = attrs
        .get("SRC_ACC")
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok()))
        .filter(|v| v.is_finite() && *v > 0.0);

    if capture_date.is_none() && provider.is_none() && resolution_m.is_none() {
        return None;
    }

    Some(WaybackPointMetadata {
        capture_date,
        provider,
        resolution_m,
        accuracy_m,
    })
}

/// Esri World Imagery Wayback client reusing `gehi-core`'s [`EgressPool`] and [`CacheManager`].
#[derive(Clone)]
pub struct WaybackClient {
    egress: Arc<EgressPool>,
    cache: Arc<CacheManager>,
    config_url: String,
    tilemap_base_url: String,
    canonical_releases: Arc<DashMap<(u32, WaybackTile), u32>>,
}

impl WaybackClient {
    /// Creates a production `WaybackClient` targeting the official Esri Wayback endpoints.
    pub fn new(egress: Arc<EgressPool>, cache: Arc<CacheManager>) -> Self {
        Self {
            egress,
            cache,
            config_url: WAYBACK_CONFIG_URL.to_string(),
            tilemap_base_url: WAYBACK_TILEMAP_BASE_URL.to_string(),
            canonical_releases: Arc::new(DashMap::new()),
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
            canonical_releases: Arc::new(DashMap::new()),
        }
    }

    /// Pre-warms `waybackconfig.json` into L1/L2 cache and primes persistent HTTP/2 connections to
    /// `wayback.maptiles.arcgis.com` so the first Esri query or tile fetch avoids cold TLS handshakes.
    pub async fn prewarm(&self) -> Result<()> {
        let releases = self.fetch_releases(false).await?;
        if let Some(first) = releases.first() {
            let z0_tile = WaybackTile { z: 0, x: 0, y: 0 };
            self.egress.spawn_prewarm(vec![first.tile_url(z0_tile)]);
        }
        Ok(())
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

        let latest_release = releases[0].release_num;
        let changes_cache_key = format!(
            "wayback:changes:v1:{latest_release}:{}/{}/{}",
            tile.z, tile.y, tile.x
        );
        let index_by_num: Arc<HashMap<u32, usize>> = Arc::new(
            releases
                .iter()
                .enumerate()
                .map(|(i, r)| (r.release_num, i))
                .collect(),
        );

        if let Ok(Some(cached)) = self.cache.get_packet(&changes_cache_key, 0).await
            && let Ok(nums) = serde_json::from_slice::<Vec<u32>>(&cached)
        {
            let mut changed: Vec<WaybackRelease> = nums
                .into_iter()
                .filter_map(|num| index_by_num.get(&num).map(|&i| releases[i].clone()))
                .collect();
            changed.sort_by(|a, b| {
                b.release_date
                    .cmp(&a.release_date)
                    .then_with(|| b.release_num.cmp(&a.release_num))
            });
            return Ok(changed);
        }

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

        let cached_nums: Vec<u32> = changed.iter().map(|r| r.release_num).collect();
        if let Ok(encoded) = serde_json::to_vec(&cached_nums) {
            let _ = self.cache.put_packet(&changes_cache_key, 0, encoded).await;
        }

        Ok(changed)
    }

    /// Queries local Wayback historical changes across `min_zoom..=max_zoom` at `(lon, lat)`
    /// concurrently, with empty-zoom early pruning for high zooms (`z >= 18`) where `releases[0]`
    /// reports zero tile coverage.
    pub async fn query_multi_zoom_changes(
        &self,
        lon: f64,
        lat: f64,
        min_zoom: u8,
        max_zoom: u8,
    ) -> Result<Vec<(u8, WaybackTile, Vec<WaybackRelease>)>> {
        let clamped_max = max_zoom.min(WAYBACK_MAX_ZOOM);
        if min_zoom > clamped_max {
            return Ok(Vec::new());
        }
        let releases = Arc::new(self.fetch_releases(false).await?);
        if releases.is_empty() {
            return Ok(Vec::new());
        }
        let latest_num = releases[0].release_num;
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TILEMAP_PROBES));
        let mut join_set = JoinSet::new();

        for z in min_zoom..=clamped_max {
            let tile = WaybackTile::from_lon_lat(lon, lat, z)?;
            let client = self.clone();
            let rels = Arc::clone(&releases);
            let sem_clone = Arc::clone(&sem);
            join_set.spawn(async move {
                let _permit = sem_clone
                    .acquire_owned()
                    .await
                    .map_err(|_| GehiError::cancelled("Wayback multi-zoom semaphore closed"))?;

                // Fast empty-zoom prune for high zooms (z >= 18): if the newest release reports
                // data=[0] and no select fallback, no older release covers this tile either.
                if z >= 18 {
                    let changes_key = format!(
                        "wayback:changes:v1:{latest_num}:{}/{}/{}",
                        tile.z, tile.y, tile.x
                    );
                    if client
                        .cache
                        .get_packet(&changes_key, 0)
                        .await
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        let head = client.fetch_tilemap_entry(latest_num, tile).await?;
                        let has_tile = head.data.first().copied().unwrap_or(0) == 1;
                        let has_sel = head.select.first().copied().is_some_and(|v| v != 0);
                        if !has_tile && !has_sel {
                            let _ = client
                                .cache
                                .put_packet(&changes_key, 0, b"[]".to_vec())
                                .await;
                            return Ok::<_, GehiError>((z, tile, Vec::new()));
                        }
                    }
                }

                let changed = client.query_local_changes_for_tile(&rels, tile).await?;
                Ok::<_, GehiError>((z, tile, changed))
            });
        }

        let mut results = Vec::with_capacity((clamped_max - min_zoom + 1) as usize);
        while let Some(joined) = join_set.join_next().await {
            let item = joined
                .map_err(|e| GehiError::io(format!("Wayback multi-zoom task panicked: {e}")))??;
            results.push(item);
        }
        results.sort_by_key(|(z, _, _)| *z);
        Ok(results)
    }

    /// Queries real satellite acquisition metadata (`SRC_DATE`, sensor/provider, `SRC_RES`,
    /// `SRC_ACC`) from `release.metadata_layer_url` for `(lon, lat, z)`, cached in SQLite.
    ///
    /// Best-effort: returns `None` cleanly if `metadata_layer_url` is absent, times out, or fails.
    pub async fn query_point_metadata(
        &self,
        release: &WaybackRelease,
        lon: f64,
        lat: f64,
        z: u8,
    ) -> Option<WaybackPointMetadata> {
        let base_url = release
            .metadata_url
            .as_deref()?
            .trim()
            .trim_end_matches('/');
        if base_url.is_empty() {
            return None;
        }
        let tile = WaybackTile::from_lon_lat(lon, lat, z.min(WAYBACK_MAX_ZOOM)).ok()?;
        let layer_id = 23u8.saturating_sub(z.min(WAYBACK_MAX_ZOOM)).min(13);
        let cache_key = format!(
            "wayback:meta:v1:{}:{}:{}/{}",
            release.release_num, layer_id, tile.x, tile.y
        );

        if let Ok(Some(cached)) = self.cache.get_packet(&cache_key, 0).await {
            if cached.as_slice() == b"null" {
                return None;
            }
            if let Ok(parsed) = serde_json::from_slice::<WaybackPointMetadata>(&cached) {
                return Some(parsed);
            }
        }

        let url = format!(
            "{base_url}/{layer_id}/query?geometry={lon:.6},{lat:.6}&geometryType=esriGeometryPoint&inSR=4326&spatialRel=esriSpatialRelIntersects&outFields=SRC_DATE,SRC_DATE2,SRC_RES,SRC_ACC,NICE_NAME,NICE_DESC,SRC_DESC&returnGeometry=false&f=json"
        );
        let fetch_res = tokio::time::timeout(
            METADATA_QUERY_TIMEOUT,
            self.egress.fetch_bytes_prefer_fast(&url, None, false),
        )
        .await;

        let raw = match fetch_res {
            Ok(Ok(FetchOutcome::Bytes { data, .. })) => data,
            _ => return None,
        };

        let meta = parse_wayback_metadata_json(&raw);
        if let Some(ref m) = meta {
            if let Ok(encoded) = serde_json::to_vec(m) {
                let _ = self.cache.put_packet(&cache_key, 0, encoded).await;
            }
        } else {
            let _ = self.cache.put_packet(&cache_key, 0, b"null".to_vec()).await;
        }
        meta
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
                match egress.fetch_bytes_prefer_fast(&url, None, false).await? {
                    FetchOutcome::Bytes { data, .. } => Ok(data.to_vec()),
                    FetchOutcome::NotFound => Ok(br#"{"data":[0]}"#.to_vec()),
                    FetchOutcome::NotModified => Ok(br#"{"data":[0]}"#.to_vec()),
                }
            })
            .await?;

        let parsed: TilemapResponse = serde_json::from_slice(&raw).map_err(|e| {
            GehiError::protocol(format!(
                "Failed to parse Esri tilemap JSON for release {release_num} tile ({}/{}/{}): {e}",
                tile.z, tile.x, tile.y
            ))
        })?;

        if parsed.data.first().copied().unwrap_or(0) == 1
            && let Some(sel_num) = parsed.select.first().copied()
            && sel_num != 0
            && sel_num != release_num
            && self.canonical_releases.len() < MAX_CANONICAL_RELEASE_ENTRIES
        {
            self.canonical_releases.insert((release_num, tile), sel_num);
        }

        Ok(parsed)
    }

    async fn fetch_tilemap_block(
        &self,
        release_num: u32,
        block: TilemapBlock,
    ) -> Result<Option<TilemapResponse>> {
        let cache_key = format!(
            "wayback:tilemap_blk:{release_num}/{}/{}/{}/{}/{}",
            block.z, block.top, block.left, block.width, block.height
        );
        let url = format!(
            "{}/{release_num}/{}/{}/{}/{}/{}",
            self.tilemap_base_url, block.z, block.top, block.left, block.width, block.height
        );

        let egress = Arc::clone(&self.egress);
        let raw = match self.cache.get_packet(&cache_key, 0).await? {
            Some(bytes) => bytes,
            None => match egress.fetch_bytes_prefer_fast(&url, None, false).await {
                Ok(FetchOutcome::Bytes { data, .. }) => {
                    let v = data.to_vec();
                    let _ = self.cache.put_packet(&cache_key, 0, v.clone()).await;
                    Arc::new(v)
                }
                // Gracefully fall back to 1x1 probing when mock/custom servers reject 6-segment block URLs.
                Ok(FetchOutcome::NotFound | FetchOutcome::NotModified) | Err(_) => return Ok(None),
            },
        };

        let parsed: TilemapResponse = match serde_json::from_slice(&raw) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let Some(ref loc) = parsed.location else {
            return Ok(None);
        };
        let expected = (loc.width as usize).saturating_mul(loc.height as usize);
        if expected == 0 || parsed.data.len() < expected {
            return Ok(None);
        }
        Ok(Some(parsed))
    }

    async fn walk_tilemap_block_segment(
        &self,
        releases: &[WaybackRelease],
        index_by_num: &HashMap<u32, usize>,
        block: TilemapBlock,
        aoi_tiles: &HashSet<WaybackTile>,
        seg_start: usize,
        seg_end: usize,
    ) -> Result<Option<Vec<(usize, WaybackTile)>>> {
        let mut discovered = Vec::new();
        let mut idx = seg_start;
        while idx < seg_end {
            let rel_num = releases[idx].release_num;
            let Some(resp) = self.fetch_tilemap_block(rel_num, block).await? else {
                return Ok(None);
            };
            let (found, next_idx) = eval_tilemap_block_step(
                index_by_num,
                idx,
                rel_num,
                block,
                &resp,
                aoi_tiles,
                &self.canonical_releases,
            );
            discovered.extend(found);
            if next_idx == usize::MAX || next_idx <= idx {
                break;
            }
            idx = next_idx;
        }
        Ok(Some(discovered))
    }

    async fn query_block_changes(
        &self,
        releases: &[WaybackRelease],
        index_by_num: &Arc<HashMap<u32, usize>>,
        block: TilemapBlock,
        aoi_tiles: &Arc<HashSet<WaybackTile>>,
    ) -> Result<Option<Vec<(usize, WaybackTile)>>> {
        let n = releases.len();
        if n == 0 {
            return Ok(Some(Vec::new()));
        }
        if n < PARALLEL_SKIP_CHAIN_MIN_RELEASES {
            return self
                .walk_tilemap_block_segment(releases, index_by_num, block, aoi_tiles, 0, n)
                .await;
        }

        let num_anchors = (n / 4).clamp(2, PARALLEL_SKIP_CHAIN_MAX_SEGMENTS);
        let anchors: Vec<usize> = (0..num_anchors).map(|i| i * n / num_anchors).collect();

        // Round 1: Probe evenly spaced block anchors concurrently.
        let mut anchor_set = JoinSet::new();
        for (slot, &anchor_idx) in anchors.iter().enumerate() {
            let client = self.clone();
            let rel_num = releases[anchor_idx].release_num;
            anchor_set.spawn(async move {
                let resp = client.fetch_tilemap_block(rel_num, block).await?;
                Ok::<_, GehiError>((slot, anchor_idx, rel_num, resp))
            });
        }

        let mut discovered = Vec::new();
        let mut anchor_next = vec![n; num_anchors];
        while let Some(joined) = anchor_set.join_next().await {
            let (slot, anchor_idx, rel_num, resp_opt) = joined
                .map_err(|e| GehiError::io(format!("Wayback block anchor task panicked: {e}")))??;
            let Some(resp) = resp_opt else {
                anchor_set.abort_all();
                return Ok(None);
            };
            let (found, next_idx) = eval_tilemap_block_step(
                index_by_num,
                anchor_idx,
                rel_num,
                block,
                &resp,
                aoi_tiles,
                &self.canonical_releases,
            );
            discovered.extend(found);
            anchor_next[slot] = next_idx.min(n);
        }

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

        if !segments.is_empty() {
            let shared_releases: Arc<[WaybackRelease]> = Arc::from(releases);
            let mut seg_set = JoinSet::new();
            for (seg_start, seg_end) in segments {
                let client = self.clone();
                let rels = Arc::clone(&shared_releases);
                let idx_map = Arc::clone(index_by_num);
                let tiles_ref = Arc::clone(aoi_tiles);
                seg_set.spawn(async move {
                    client
                        .walk_tilemap_block_segment(
                            &rels, &idx_map, block, &tiles_ref, seg_start, seg_end,
                        )
                        .await
                });
            }
            while let Some(joined) = seg_set.join_next().await {
                let Some(seg_found) = joined.map_err(|e| {
                    GehiError::io(format!("Wayback block segment task panicked: {e}"))
                })??
                else {
                    seg_set.abort_all();
                    return Ok(None);
                };
                discovered.extend(seg_found);
            }
        }

        Ok(Some(discovered))
    }

    /// Evaluates Wayback release availability across an AOI at zoom `z`.
    ///
    /// Prefers 2D bundle-aligned `/tilemap/{release}/{z}/{top}/{left}/{w}/{h}` block probing
    /// (cutting HTTP requests by ~5–10× and computing true viewport tile coverage), with
    /// automatic fallback to concurrent 1×1 tile probing when block queries are unsupported or
    /// the AOI exceeds `MAX_AOI_TILEMAP_BLOCKS`.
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

        let releases = Arc::new(self.fetch_releases(false).await?);

        // Fast path: 2D block tilemap probing (1..=4 blocks cover entire 1080p/4K viewport!)
        if let Some(blocks) = build_aoi_tilemap_blocks(&all_tiles) {
            let aoi_tile_set: Arc<HashSet<WaybackTile>> =
                Arc::new(all_tiles.iter().copied().collect());
            let index_by_num: Arc<HashMap<u32, usize>> = Arc::new(
                releases
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (r.release_num, i))
                    .collect(),
            );
            let mut block_set = JoinSet::new();
            for block in blocks {
                let client = self.clone();
                let rels = Arc::clone(&releases);
                let idx_map = Arc::clone(&index_by_num);
                let tile_set = Arc::clone(&aoi_tile_set);
                block_set.spawn(async move {
                    client
                        .query_block_changes(&rels, &idx_map, block, &tile_set)
                        .await
                });
            }

            let mut all_block_ok = true;
            let mut per_release_tiles: BTreeMap<u32, (WaybackRelease, HashSet<WaybackTile>)> =
                BTreeMap::new();
            while let Some(joined) = block_set.join_next().await {
                match joined
                    .map_err(|e| GehiError::io(format!("Wayback block probe panicked: {e}")))??
                {
                    Some(found) => {
                        for (rel_idx, tile) in found {
                            let rel = &releases[rel_idx];
                            per_release_tiles
                                .entry(rel.release_num)
                                .or_insert_with(|| (rel.clone(), HashSet::new()))
                                .1
                                .insert(tile);
                        }
                    }
                    None => {
                        all_block_ok = false;
                        block_set.abort_all();
                        break;
                    }
                }
            }

            if all_block_ok {
                let sampled_count = all_tiles.len();
                let mut results: Vec<WaybackDateCoverage> = per_release_tiles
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
                    .map(|(rel, changed_set)| {
                        let changed_tiles = changed_set.len();
                        WaybackDateCoverage {
                            release_num: rel.release_num,
                            release_date: rel.release_date,
                            item_title: rel.item_title,
                            sampled_tiles: sampled_count,
                            changed_tiles,
                            coverage_ratio: (changed_tiles as f64) / (sampled_count as f64),
                        }
                    })
                    .collect();

                results.sort_by(|a, b| {
                    b.release_date
                        .cmp(&a.release_date)
                        .then_with(|| b.release_num.cmp(&a.release_num))
                });
                return Ok(results);
            }
        }

        // Fallback path: concurrent 1×1 probing over representative tiles (single-wave at 16 concurrency)
        let sampled_tiles = select_representative_tiles(&all_tiles, MAX_AOI_SAMPLE_TILES);
        let sampled_count = sampled_tiles.len();
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_TILEMAP_PROBES));
        let mut tasks = Vec::with_capacity(sampled_count);

        for tile in sampled_tiles {
            let sem = Arc::clone(&sem);
            let releases = Arc::clone(&releases);
            let client = self.clone();

            tasks.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.map_err(|_| {
                    GehiError::cancelled("Wayback availability probe semaphore closed")
                })?;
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

        let canonical_rel = self
            .canonical_releases
            .get(&(release.release_num, tile))
            .map(|r| *r)
            .unwrap_or(release.release_num);
        let cache_key = format!("wayback:{canonical_rel}/{}/{}/{}", tile.z, tile.x, tile.y);
        let egress = Arc::clone(&self.egress);
        let cache = Arc::clone(&self.cache);
        let url_for_fetch = url.clone();

        let bytes = self
            .cache
            .get_or_load_tile(
                &cache_key,
                canonical_rel,
                release.release_date.0,
                false,
                move || async move {
                    match egress
                        .fetch_bytes_prefer_fast(&url_for_fetch, None, true)
                        .await?
                    {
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
    /// egress pool's full AIMD/BBR concurrency limit (no artificial 64 cap) and preserving input
    /// ordering.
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

        let max_inflight = self.egress.total_max_concurrency().max(1);
        let mut join_set = JoinSet::new();
        let mut ordered: Vec<Option<(WaybackTile, Vec<u8>)>> = vec![None; tiles.len()];
        let mut next_spawn = 0usize;

        while next_spawn < tiles.len() || !join_set.is_empty() {
            while next_spawn < tiles.len() && join_set.len() < max_inflight {
                let idx = next_spawn;
                let tile = tiles[idx];
                next_spawn += 1;
                let client = self.clone();
                let rel = release.clone();
                join_set.spawn(async move {
                    let res = client.fetch_tile_jpeg(&rel, tile).await;
                    (idx, tile, res)
                });
            }

            if let Some(joined) = join_set.join_next().await {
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
        }

        Ok(ordered.into_iter().flatten().collect())
    }

    /// Checks whether a Wayback tile is already present in L1 or L3 cache (zero network I/O).
    pub async fn is_tile_cached(&self, release: &WaybackRelease, tile: WaybackTile) -> bool {
        let canonical_rel = self
            .canonical_releases
            .get(&(release.release_num, tile))
            .map(|r| *r)
            .unwrap_or(release.release_num);
        let cache_key = format!("wayback:{canonical_rel}/{}/{}/{}", tile.z, tile.x, tile.y);
        self.cache
            .has_tile(&cache_key, canonical_rel, release.release_date.0, false)
            .await
            .unwrap_or(false)
    }

    /// Concurrently fetches a globally deduplicated set of `(release, tile)` pairs across a batch
    /// of Wayback tasks at full AIMD/BBR concurrency, returning a shared map keyed by
    /// `(release_num, WaybackTile)`.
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

        let max_inflight = self.egress.total_max_concurrency().max(1);
        let mut join_set = JoinSet::new();
        let mut map: HashMap<(u32, WaybackTile), Arc<Vec<u8>>> = HashMap::with_capacity(seen.len());
        let mut next_spawn = 0usize;

        while next_spawn < unique.len() || !join_set.is_empty() {
            while next_spawn < unique.len() && join_set.len() < max_inflight {
                let (rel, tile) = unique[next_spawn].clone();
                next_spawn += 1;
                let client = self.clone();
                join_set.spawn(async move {
                    let res = client.fetch_tile_jpeg(&rel, tile).await;
                    (rel.release_num, tile, res)
                });
            }

            if let Some(joined) = join_set.join_next().await {
                let (rel_num, tile, res) = joined.map_err(|e| {
                    GehiError::io(format!("Wayback batch prefetch task panicked: {e}"))
                })?;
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
        }

        Ok(map)
    }

    pub(super) fn max_download_concurrency(&self) -> usize {
        self.egress.total_max_concurrency().max(1)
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
