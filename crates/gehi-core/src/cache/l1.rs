use crate::error::Result;
use moka::future::Cache;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

const NEGATIVE_TTL_SECS: u64 = 600; // 10-minute TTL for confirmed 404 URLs
const NEGATIVE_MAX_CAPACITY: u64 = 200_000;

/// In-memory entry for the cached `dbRoot.v5` blob.
#[derive(Debug, Clone)]
pub struct L1DbRootEntry {
    pub raw_bytes: Vec<u8>,
    pub last_modified: Option<String>,
    pub fetched_at: u64,
}

/// Snapshot of L1 in-memory cache metrics.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct L1Stats {
    pub packet_entries: u64,
    pub packet_bytes: u64,
    pub tile_entries: u64,
    pub tile_bytes: u64,
    pub negative_entries: u64,
    pub hits: u64,
    pub misses: u64,
}

/// Byte-weighted L1 in-memory cache built on `moka::future::Cache` with
/// built-in async Single-Flight coalescing and a 10-minute 404 negative cache.
pub struct L1Cache {
    dbroot: RwLock<Option<L1DbRootEntry>>,
    packets: Cache<String, Arc<Vec<u8>>>,
    tiles: Cache<String, Arc<Vec<u8>>>,
    negative: Cache<String, ()>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl L1Cache {
    pub fn new(packet_mb: u64, tile_mb: u64) -> Self {
        let packet_cap = packet_mb.max(1).saturating_mul(1024 * 1024);
        let tile_cap = tile_mb.max(1).saturating_mul(1024 * 1024);

        let packets = Cache::builder()
            .max_capacity(packet_cap)
            .weigher(|k: &String, v: &Arc<Vec<u8>>| -> u32 {
                k.len().saturating_add(v.len()).clamp(1, u32::MAX as usize) as u32
            })
            .build();

        let tiles = Cache::builder()
            .max_capacity(tile_cap)
            .weigher(|k: &String, v: &Arc<Vec<u8>>| -> u32 {
                k.len().saturating_add(v.len()).clamp(1, u32::MAX as usize) as u32
            })
            .build();

        let negative = Cache::builder()
            .max_capacity(NEGATIVE_MAX_CAPACITY)
            .time_to_live(Duration::from_secs(NEGATIVE_TTL_SECS))
            .build();

        Self {
            dbroot: RwLock::new(None),
            packets,
            tiles,
            negative,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn get_dbroot(&self) -> Option<L1DbRootEntry> {
        let guard = self
            .dbroot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let res = guard.clone();
        if res.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    pub fn put_dbroot(&self, entry: L1DbRootEntry) {
        let mut guard = self
            .dbroot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(entry);
    }

    pub fn clear_dbroot(&self) {
        let mut guard = self
            .dbroot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    pub async fn get_packet(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        let res = self.packets.get(key).await;
        if res.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    pub async fn insert_packet(&self, key: String, value: Arc<Vec<u8>>) {
        self.packets.insert(key, value).await;
    }

    /// Async Single-Flight lookup/load for a quadtree packet.
    /// Concurrent callers requesting the same `key` coalesce onto a single `init` future.
    pub async fn try_get_packet_with<F>(&self, key: String, init: F) -> Result<Arc<Vec<u8>>>
    where
        F: Future<Output = Result<Arc<Vec<u8>>>>,
    {
        if let Some(hit) = self.packets.get(&key).await {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.packets
            .try_get_with(key, init)
            .await
            .map_err(Arc::unwrap_or_clone)
    }

    pub async fn get_tile(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        let res = self.tiles.get(key).await;
        if res.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    pub fn contains_tile(&self, key: &str) -> bool {
        self.tiles.contains_key(key)
    }

    pub async fn insert_tile(&self, key: String, value: Arc<Vec<u8>>) {
        self.tiles.insert(key, value).await;
    }

    /// Async Single-Flight lookup/load for a tile payload.
    pub async fn try_get_tile_with<F>(&self, key: String, init: F) -> Result<Arc<Vec<u8>>>
    where
        F: Future<Output = Result<Arc<Vec<u8>>>>,
    {
        if let Some(hit) = self.tiles.get(&key).await {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.tiles
            .try_get_with(key, init)
            .await
            .map_err(Arc::unwrap_or_clone)
    }

    pub async fn is_missing(&self, url: &str) -> bool {
        self.negative.get(url).await.is_some()
    }

    pub async fn mark_missing(&self, url: &str) {
        self.negative.insert(url.to_owned(), ()).await;
    }

    pub fn invalidate_packets(&self) {
        self.packets.invalidate_all();
    }

    pub fn invalidate_tiles(&self) {
        self.tiles.invalidate_all();
    }

    pub fn invalidate_negative(&self) {
        self.negative.invalidate_all();
    }

    pub fn invalidate_all(&self) {
        self.clear_dbroot();
        self.packets.invalidate_all();
        self.tiles.invalidate_all();
        self.negative.invalidate_all();
    }

    pub async fn sync_pending(&self) {
        self.packets.run_pending_tasks().await;
        self.tiles.run_pending_tasks().await;
        self.negative.run_pending_tasks().await;
    }

    pub async fn stats(&self) -> L1Stats {
        self.sync_pending().await;
        L1Stats {
            packet_entries: self.packets.entry_count(),
            packet_bytes: self.packets.weighted_size(),
            tile_entries: self.tiles.entry_count(),
            tile_bytes: self.tiles.weighted_size(),
            negative_entries: self.negative.entry_count(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }
}
