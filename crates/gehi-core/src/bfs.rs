//! 4-level BFS `qp-*` quadtree packet aggregator and ancestor fallback resolver.

use crate::cache::CacheManager;
use crate::egress::{EgressPool, FetchOutcome};
use crate::error::{ErrorCode, GehiError, Result};
use crate::proto::{
    Keystream, PacketNode, QuadtreePacket, packet_url, parse_quadtree_packet, unpack_zlib,
};
use crate::tile::KeyholeTile;
use dashmap::DashSet;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::task::JoinSet;

const SUBINDEX_STEP: usize = 4;
const MAX_WAVE_IN_FLIGHT: usize = 256;
const PARSED_PACKET_CACHE_CAPACITY: u64 = 16_384;

/// Point-in-time snapshot of BFS quadtree packet telemetry counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BfsMetricsSnapshot {
    pub qp_requests_http: u64,
    pub qp_cache_hits: u64,
    pub qp_packets_unique: u64,
}

/// Shared atomic telemetry counters for `qp-*` packet fetching.
#[derive(Debug, Default)]
pub struct BfsMetrics {
    pub qp_requests_http: AtomicU64,
    pub qp_cache_hits: AtomicU64,
    pub qp_packets_unique: AtomicU64,
    seen_packets: DashSet<(String, u32)>,
}

impl BfsMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_unique_packet(&self, prefix: &str, epoch: u32) {
        if self.seen_packets.insert((prefix.to_owned(), epoch)) {
            self.qp_packets_unique.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> BfsMetricsSnapshot {
        BfsMetricsSnapshot {
            qp_requests_http: self.qp_requests_http.load(Ordering::Relaxed),
            qp_cache_hits: self.qp_cache_hits.load(Ordering::Relaxed),
            qp_packets_unique: self.qp_packets_unique.load(Ordering::Relaxed),
        }
    }
}

/// Fetches, decrypts, decompresses, parses, and caches `qp-*` quadtree packets using
/// `EgressPool` + L1 `moka` Single-Flight + L2 `meta.sqlite` + parsed-packet LRU.
#[derive(Clone)]
pub struct PacketFetcher {
    egress: Arc<EgressPool>,
    cache: Arc<CacheManager>,
    parsed_packets: Cache<(String, u32), Arc<QuadtreePacket>>,
    base_url_override: Option<String>,
    metrics: Arc<BfsMetrics>,
}

impl PacketFetcher {
    pub fn new(
        egress: Arc<EgressPool>,
        cache: Arc<CacheManager>,
        base_url_override: Option<String>,
        metrics: Arc<BfsMetrics>,
    ) -> Self {
        let parsed_packets = Cache::builder()
            .max_capacity(PARSED_PACKET_CACHE_CAPACITY)
            .build();

        Self {
            egress,
            cache,
            parsed_packets,
            base_url_override: base_url_override.map(|s| s.trim_end_matches('/').to_owned()),
            metrics,
        }
    }

    /// Builds the `qp-*` packet URL, honoring `base_url_override` in mock-server tests.
    pub fn packet_url_for(&self, prefix: &str, epoch: u32) -> String {
        match &self.base_url_override {
            Some(base) => format!("{base}/flatfile?db=tm&qp-{prefix}-q.{epoch}"),
            None => packet_url(prefix, epoch),
        }
    }

    /// Clears the in-memory parsed `QuadtreePacket` cache (called on `CacheClearScope::Packets | All`).
    pub fn invalidate_parsed(&self) {
        self.parsed_packets.invalidate_all();
    }

    pub fn metrics_snapshot(&self) -> BfsMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Fetches a `qp-*` packet, returning `Ok(None)` on confirmed HTTP 404 (or negative cache hit)
    /// and `Ok(Some((packet, fetched_via_http)))` when present.
    pub async fn fetch_packet_opt(
        &self,
        prefix: &str,
        epoch: u32,
        keystream: &Arc<Keystream>,
    ) -> Result<Option<(Arc<QuadtreePacket>, bool)>> {
        KeyholeTile::validate_path(prefix)?;
        if epoch == 0 {
            return Err(GehiError::invalid_input(format!(
                "Quadtree packet epoch must be > 0 for prefix '{prefix}'"
            )));
        }

        let cache_key = (prefix.to_owned(), epoch);
        if let Some(pkt) = self.parsed_packets.get(&cache_key).await {
            self.metrics.qp_cache_hits.fetch_add(1, Ordering::Relaxed);
            self.metrics.record_unique_packet(prefix, epoch);
            return Ok(Some((pkt, false)));
        }

        let url = self.packet_url_for(prefix, epoch);
        if self.cache.is_missing(&url).await {
            return Ok(None);
        }

        let did_http = Arc::new(AtomicBool::new(false));
        let did_http_loader = Arc::clone(&did_http);
        let egress = Arc::clone(&self.egress);
        let cache = Arc::clone(&self.cache);
        let ks = Arc::clone(keystream);
        let metrics = Arc::clone(&self.metrics);
        let url_loader = url.clone();
        let prefix_owned = prefix.to_owned();

        let load_res = self
            .cache
            .get_or_load_packet(prefix, epoch, move || async move {
                did_http_loader.store(true, Ordering::Relaxed);
                metrics.qp_requests_http.fetch_add(1, Ordering::Relaxed);

                match egress.fetch_bytes_prefer_fast(&url_loader, None, true).await? {
                    FetchOutcome::NotFound => {
                        cache.mark_missing(&url_loader).await;
                        Err(GehiError::no_data(format!(
                            "Quadtree packet not found: qp-{prefix_owned}-q.{epoch}"
                        )))
                    }
                    FetchOutcome::NotModified => Err(GehiError::protocol(format!(
                        "Unexpected 304 Not Modified for quadtree packet qp-{prefix_owned}-q.{epoch}"
                    ))),
                    FetchOutcome::Bytes { data, .. } => {
                        let mut buf = data.to_vec();
                        ks.decrypt_in_place(&mut buf);
                        let decompressed = unpack_zlib(&buf)?;
                        // Validate proto2 structure before persisting into L1/L2 cache.
                        let _ = parse_quadtree_packet(&decompressed)?;
                        Ok(decompressed)
                    }
                }
            })
            .await;

        let decompressed = match load_res {
            Ok(bytes) => bytes,
            Err(err) if err.code == ErrorCode::NoData => return Ok(None),
            Err(err) => return Err(err),
        };

        let pkt = Arc::new(parse_quadtree_packet(&decompressed)?);
        self.parsed_packets
            .insert(cache_key, Arc::clone(&pkt))
            .await;

        let fetched_via_http = did_http.load(Ordering::Relaxed);
        if !fetched_via_http {
            self.metrics.qp_cache_hits.fetch_add(1, Ordering::Relaxed);
        }
        self.metrics.record_unique_packet(prefix, epoch);

        Ok(Some((pkt, fetched_via_http)))
    }

    /// Fetches a `qp-*` packet or returns `ErrorCode::NoData` if 404.
    pub async fn fetch_packet(
        &self,
        prefix: &str,
        epoch: u32,
        keystream: &Arc<Keystream>,
    ) -> Result<Arc<QuadtreePacket>> {
        self.fetch_packet_opt(prefix, epoch, keystream)
            .await?
            .map(|(pkt, _)| pkt)
            .ok_or_else(|| {
                GehiError::no_data(format!("Quadtree packet not found: qp-{prefix}-q.{epoch}"))
            })
    }
}

/// Collection of resolved `QuadtreePacket`s indexed by prefix (`"0"`, `"0301"`, `"03013203"`, ...).
#[derive(Debug, Clone)]
pub struct BfsPacketTree {
    pub packets: HashMap<String, Arc<QuadtreePacket>>,
    pub stats: BfsMetricsSnapshot,
}

impl BfsPacketTree {
    pub fn empty() -> Self {
        Self {
            packets: HashMap::new(),
            stats: BfsMetricsSnapshot::default(),
        }
    }

    /// Looks up the `PacketNode` for `tile` inside its containing packet.
    pub fn get_node(&self, tile: &KeyholeTile) -> Option<&PacketNode> {
        lookup_node(&self.packets, tile)
    }

    /// Resolves `target` or walks up ancestors up to `fallback_levels` (while `level >= 2`)
    /// until `accept(node)` returns `true`, reusing already-resolved ancestor packets.
    pub fn resolve_tile_with_fallback<F>(
        &self,
        target: &KeyholeTile,
        fallback_levels: u8,
        accept: F,
    ) -> Option<(KeyholeTile, &PacketNode)>
    where
        F: Fn(&PacketNode) -> bool,
    {
        resolve_tile_with_fallback(&self.packets, target, fallback_levels, accept)
    }
}

/// Returns the prefix of the `QuadtreePacket` containing `path` (`"0"` for len <= 4, else 4-char aligned prefix).
pub fn containing_packet_prefix(path: &str) -> &str {
    if path.len() <= SUBINDEX_STEP {
        "0"
    } else {
        let start = ((path.len() - 1) / SUBINDEX_STEP) * SUBINDEX_STEP;
        &path[..start]
    }
}

/// Looks up `tile`'s `PacketNode` in a resolved packet map.
pub fn lookup_node<'a>(
    packets: &'a HashMap<String, Arc<QuadtreePacket>>,
    tile: &KeyholeTile,
) -> Option<&'a PacketNode> {
    let prefix = containing_packet_prefix(&tile.path);
    packets.get(prefix)?.nodes.get(&tile.subindex)
}

/// Resolves `target` or walks up to `fallback_levels` ancestors (stopping at `level >= 2`)
/// until `accept(node)` returns `true`.
pub fn resolve_tile_with_fallback<'a, F>(
    packets: &'a HashMap<String, Arc<QuadtreePacket>>,
    target: &KeyholeTile,
    fallback_levels: u8,
    accept: F,
) -> Option<(KeyholeTile, &'a PacketNode)>
where
    F: Fn(&PacketNode) -> bool,
{
    let mut cur = target.clone();
    let mut steps: u8 = 0;

    loop {
        if let Some(node) = lookup_node(packets, &cur)
            && accept(node)
        {
            return Some((cur, node));
        }

        if steps >= fallback_levels || cur.level <= 2 {
            return None;
        }

        let parent = cur.parent()?;
        if parent.level < 2 {
            return None;
        }
        cur = parent;
        steps += 1;
    }
}

/// Extracts deduplicated 4-char prefix waves (`depth = 4, 8, 12, ...`) for `tiles`
/// (and their ancestors up to `fallback_levels`).
pub fn extract_prefix_waves(tiles: &[KeyholeTile], fallback_levels: u8) -> Vec<Vec<KeyholeTile>> {
    let mut waves: Vec<BTreeMap<String, KeyholeTile>> = Vec::new();

    for tile in tiles {
        // Every ancestor of `tile` shares a prefix of `tile.packet_prefixes()`, so collecting
        // `tile.packet_prefixes()` covers both `tile` and all its fallback ancestors.
        // We still iterate any explicit ancestor if needed for defensive clarity.
        let prefixes = tile.packet_prefixes();
        for (wave_idx, prefix_tile) in prefixes.into_iter().enumerate() {
            if wave_idx >= waves.len() {
                waves.resize_with(wave_idx + 1, BTreeMap::new);
            }
            waves[wave_idx]
                .entry(prefix_tile.path.clone())
                .or_insert(prefix_tile);
        }

        if fallback_levels > 0 {
            let mut cur = tile.clone();
            for _ in 0..fallback_levels {
                let Some(parent) = cur.parent() else {
                    break;
                };
                if parent.level < 2 {
                    break;
                }
                for (wave_idx, prefix_tile) in parent.packet_prefixes().into_iter().enumerate() {
                    if wave_idx >= waves.len() {
                        waves.resize_with(wave_idx + 1, BTreeMap::new);
                    }
                    waves[wave_idx]
                        .entry(prefix_tile.path.clone())
                        .or_insert(prefix_tile);
                }
                cur = parent;
            }
        }
    }

    waves
        .into_iter()
        .map(|m| m.into_values().collect())
        .collect()
}

/// Executes 4-level BFS `qp-*` packet aggregation for `target_tiles`.
///
/// 1. Fetches root packet `"0"` at `root_epoch`.
/// 2. Extracts unique 4-char prefix waves (`depth = 4, 8, 12, ...`).
/// 3. For each wave, prunes branches where parent packet is missing or `cache_node_epoch == 0`,
///    and fetches remaining wave packets concurrently with Single-Flight + L2 cache deduplication.
/// 4. Reuses fetched packets across all zoom levels with zero duplicate HTTP requests.
pub async fn fetch_packets_bfs(
    fetcher: &PacketFetcher,
    root_epoch: u32,
    keystream: &Arc<Keystream>,
    target_tiles: &[KeyholeTile],
    fallback_levels: u8,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<BfsPacketTree> {
    if target_tiles.is_empty() {
        return Ok(BfsPacketTree::empty());
    }

    if is_cancelled(cancel) {
        return Err(GehiError::cancelled(
            "BFS quadtree packet traversal cancelled",
        ));
    }

    let mut packets: HashMap<String, Arc<QuadtreePacket>> = HashMap::new();
    let mut run_http: u64 = 0;
    let mut run_cache_hits: u64 = 0;

    // Wave 0: always fetch root packet "0".
    match fetcher.fetch_packet_opt("0", root_epoch, keystream).await? {
        Some((root_pkt, was_http)) => {
            if was_http {
                run_http += 1;
            } else {
                run_cache_hits += 1;
            }
            packets.insert("0".to_owned(), root_pkt);
        }
        None => {
            return Ok(BfsPacketTree {
                packets,
                stats: BfsMetricsSnapshot {
                    qp_requests_http: run_http,
                    qp_cache_hits: run_cache_hits,
                    qp_packets_unique: 0,
                },
            });
        }
    }

    let waves = extract_prefix_waves(target_tiles, fallback_levels);

    for (wave_idx, wave_tiles) in waves.into_iter().enumerate() {
        if is_cancelled(cancel) {
            return Err(GehiError::cancelled(
                "BFS quadtree packet traversal cancelled",
            ));
        }

        // Gather unpruned (prefix_path, child_epoch) pairs for this wave.
        let mut wave_jobs: Vec<(String, u32)> = Vec::new();
        for prefix_tile in wave_tiles {
            if packets.contains_key(&prefix_tile.path) {
                continue;
            }
            let parent_prefix = if wave_idx == 0 {
                "0"
            } else {
                &prefix_tile.path[..wave_idx * SUBINDEX_STEP]
            };

            let Some(parent_pkt) = packets.get(parent_prefix) else {
                // Parent branch was pruned (404 or cache_node_epoch == 0).
                continue;
            };
            let Some(node) = parent_pkt.nodes.get(&prefix_tile.subindex) else {
                continue;
            };
            if node.cache_node_epoch == 0 {
                // Prune branch early: no child packet exists.
                continue;
            }

            wave_jobs.push((prefix_tile.path, node.cache_node_epoch));
        }

        if wave_jobs.is_empty() {
            // No deeper wave can have a valid parent packet.
            break;
        }

        type WaveJoinOutput = (String, Result<Option<(Arc<QuadtreePacket>, bool)>>);

        // Fetch this wave concurrently with bounded JoinSet fan-out.
        let mut join_set: JoinSet<WaveJoinOutput> = JoinSet::new();
        let mut job_iter = wave_jobs.into_iter();

        let spawn_job = |js: &mut JoinSet<WaveJoinOutput>, prefix: String, epoch: u32| {
            let fetcher = fetcher.clone();
            let ks = Arc::clone(keystream);
            js.spawn(async move {
                let res = fetcher.fetch_packet_opt(&prefix, epoch, &ks).await;
                (prefix, res)
            });
        };

        for _ in 0..MAX_WAVE_IN_FLIGHT {
            if let Some((prefix, epoch)) = job_iter.next() {
                spawn_job(&mut join_set, prefix, epoch);
            } else {
                break;
            }
        }

        while let Some(joined) = join_set.join_next().await {
            if is_cancelled(cancel) {
                join_set.abort_all();
                return Err(GehiError::cancelled(
                    "BFS quadtree packet traversal cancelled",
                ));
            }

            let (prefix, outcome) = joined
                .map_err(|e| GehiError::network(format!("BFS packet task join failure: {e}")))?;

            match outcome {
                Ok(Some((pkt, was_http))) => {
                    if was_http {
                        run_http += 1;
                    } else {
                        run_cache_hits += 1;
                    }
                    packets.insert(prefix, pkt);
                }
                Ok(None) => {
                    // HTTP 404 or negative cache hit -> prune branch silently.
                }
                Err(err) => {
                    join_set.abort_all();
                    return Err(err);
                }
            }

            if let Some((next_prefix, next_epoch)) = job_iter.next() {
                spawn_job(&mut join_set, next_prefix, next_epoch);
            }
        }
    }

    let unique = packets.len() as u64;
    Ok(BfsPacketTree {
        packets,
        stats: BfsMetricsSnapshot {
            qp_requests_http: run_http,
            qp_cache_hits: run_cache_hits,
            qp_packets_unique: unique,
        },
    })
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}
