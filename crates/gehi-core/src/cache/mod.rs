pub mod l1;
pub mod sqlite_wal;

pub use l1::{L1Cache, L1Stats};
pub use sqlite_wal::{SqliteWalStore, StoreKind, StorePruneResult, WalStoreStats};

use crate::error::{GehiError, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Persistence mode for the 3-tier cache.
///
/// - `MetaOnly` (**DEFAULT**): L1 in-memory LRU + L2 persistent `meta.sqlite` (`dbRoot` & `qp-*` packets).
///   L3 persistent `tiles.sqlite` is **disabled** and never created on disk.
/// - `Full`: L1 in-memory LRU + L2 `meta.sqlite` + L3 persistent `tiles.sqlite` (opt-in).
/// - `Off`: L1 in-memory LRU only; zero disk persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    #[default]
    MetaOnly,
    Full,
    Off,
}

/// Configuration for `CacheManager`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    pub dir: PathBuf,
    pub mode: CacheMode,
    pub l1_packet_mb: u64,
    pub l1_tile_mb: u64,
    pub max_tile_cache_bytes: u64,
    pub dbroot_ttl_secs: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            dir: default_cache_dir(),
            mode: CacheMode::MetaOnly,
            l1_packet_mb: 128,
            l1_tile_mb: 64,
            max_tile_cache_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
            dbroot_ttl_secs: 6 * 3600,                    // 6 hours
        }
    }
}

/// Cached `dbRoot.v5` entry with staleness flag derived from `dbroot_ttl_secs`.
#[derive(Debug, Clone)]
pub struct CachedDbRoot {
    pub raw_bytes: Vec<u8>,
    pub last_modified: Option<String>,
    pub fetched_at: u64,
    pub is_stale: bool,
}

/// Scope for clearing cache tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheClearScope {
    All,
    DbRoot,
    Packets,
    Tiles,
    Negative,
}

/// Aggregated statistics across L1, L2 (`meta.sqlite`), and L3 (`tiles.sqlite`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheStats {
    pub mode: CacheMode,
    pub dir: PathBuf,
    pub l1: L1Stats,
    pub l2_meta: Option<WalStoreStats>,
    pub l3_tiles: Option<WalStoreStats>,
    pub total_sqlite_lock_errors: u64,
}

/// Result of a `CacheManager::prune` call.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PruneReport {
    pub deleted_rows: u64,
    pub reclaimed_bytes: u64,
    pub remaining_bytes: u64,
}

/// Persisted per-egress BBR congestion state stored in `meta.sqlite` for cross-session warm-start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BbrWarmState {
    pub proxy_key: String,
    pub steady_window: usize,
    pub min_rtt_ms: f64,
    pub updated_at: i64,
}

/// Unified 3-tier cache manager:
/// - **L1**: In-memory byte-weighted `moka::future::Cache` with async Single-Flight + 10-min 404 negative cache.
/// - **L2**: Persistent WAL `meta.sqlite` (`dbroots`, `qp_packets`), enabled in `MetaOnly` and `Full`.
/// - **L3**: Persistent WAL `tiles.sqlite` (`tiles`), enabled **only** in `Full` mode.
pub struct CacheManager {
    config: CacheConfig,
    l1: L1Cache,
    l2_meta: Option<SqliteWalStore>,
    l3_tiles: Option<SqliteWalStore>,
}

impl CacheManager {
    pub fn new(config: CacheConfig) -> Result<Self> {
        let l1 = L1Cache::new(config.l1_packet_mb, config.l1_tile_mb);

        let l2_meta = match config.mode {
            CacheMode::MetaOnly | CacheMode::Full => {
                let store = SqliteWalStore::open(config.dir.join("meta.sqlite"), StoreKind::Meta)?;
                init_egress_bbr_schema(store.path())?;
                Some(store)
            }
            CacheMode::Off => None,
        };

        // L3 tiles.sqlite is ONLY created/opened when explicitly opted into CacheMode::Full.
        let l3_tiles = match config.mode {
            CacheMode::Full => Some(SqliteWalStore::open_with_limit(
                config.dir.join("tiles.sqlite"),
                StoreKind::Tiles,
                Some(config.max_tile_cache_bytes),
            )?),
            CacheMode::MetaOnly | CacheMode::Off => None,
        };

        Ok(Self {
            config,
            l1,
            l2_meta,
            l3_tiles,
        })
    }

    pub fn config(&self) -> &CacheConfig {
        &self.config
    }

    pub fn mode(&self) -> CacheMode {
        self.config.mode
    }

    /// Reads `dbRoot.v5` from L1 -> L2 (`meta.sqlite`).
    pub async fn get_dbroot(&self) -> Result<Option<CachedDbRoot>> {
        let now = unix_now_secs();
        if let Some(entry) = self.l1.get_dbroot() {
            let is_stale = now.saturating_sub(entry.fetched_at) >= self.config.dbroot_ttl_secs;
            return Ok(Some(CachedDbRoot {
                raw_bytes: entry.raw_bytes,
                last_modified: entry.last_modified,
                fetched_at: entry.fetched_at,
                is_stale,
            }));
        }

        if let Some(ref meta) = self.l2_meta
            && let Some(row) = meta.get_dbroot().await?
        {
            self.l1.put_dbroot(l1::L1DbRootEntry {
                raw_bytes: row.raw_bytes.clone(),
                last_modified: row.last_modified.clone(),
                fetched_at: row.fetched_at,
            });
            let is_stale = now.saturating_sub(row.fetched_at) >= self.config.dbroot_ttl_secs;
            return Ok(Some(CachedDbRoot {
                raw_bytes: row.raw_bytes,
                last_modified: row.last_modified,
                fetched_at: row.fetched_at,
                is_stale,
            }));
        }

        Ok(None)
    }

    /// Stores `dbRoot.v5` in L1 and (when not `Off`) asynchronously persists to L2 `meta.sqlite`.
    pub async fn put_dbroot(
        &self,
        raw_bytes: Vec<u8>,
        last_modified: Option<String>,
    ) -> Result<()> {
        let fetched_at = unix_now_secs();
        self.l1.put_dbroot(l1::L1DbRootEntry {
            raw_bytes: raw_bytes.clone(),
            last_modified: last_modified.clone(),
            fetched_at,
        });

        if let Some(ref meta) = self.l2_meta {
            meta.put_dbroot(raw_bytes, last_modified, fetched_at)
                .await?;
        }
        Ok(())
    }

    /// Reads a decompressed `qp-*` quadtree packet from L1 -> L2 (`meta.sqlite`).
    pub async fn get_packet(&self, path: &str, epoch: u32) -> Result<Option<Arc<Vec<u8>>>> {
        let key = packet_cache_key(path, epoch);
        if let Some(hit) = self.l1.get_packet(&key).await {
            return Ok(Some(hit));
        }

        if let Some(ref meta) = self.l2_meta
            && let Some(bytes) = meta.get_packet(path.to_owned(), epoch).await?
        {
            let arc = Arc::new(bytes);
            self.l1.insert_packet(key, Arc::clone(&arc)).await;
            return Ok(Some(arc));
        }

        Ok(None)
    }

    /// Writes a decompressed `qp-*` packet to L1 and (when not `Off`) L2 `meta.sqlite`.
    pub async fn put_packet(
        &self,
        path: &str,
        epoch: u32,
        decompressed_bytes: Vec<u8>,
    ) -> Result<()> {
        let key = packet_cache_key(path, epoch);
        let arc = Arc::new(decompressed_bytes);
        self.l1.insert_packet(key, Arc::clone(&arc)).await;

        if let Some(ref meta) = self.l2_meta {
            meta.put_packet(path.to_owned(), epoch, (*arc).clone(), unix_now_secs())
                .await?;
        }
        Ok(())
    }

    /// Single-Flight lookup for a `qp-*` packet: L1 -> L2 -> `loader` (coalesced across tasks).
    pub async fn get_or_load_packet<F, Fut>(
        &self,
        path: &str,
        epoch: u32,
        loader: F,
    ) -> Result<Arc<Vec<u8>>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>>>,
    {
        let key = packet_cache_key(path, epoch);
        let path_owned = path.to_owned();
        self.l1
            .try_get_packet_with(key, async move {
                if let Some(ref meta) = self.l2_meta
                    && let Some(bytes) = meta.get_packet(path_owned.clone(), epoch).await?
                {
                    return Ok(Arc::new(bytes));
                }
                let loaded = loader().await?;
                let arc = Arc::new(loaded);
                if let Some(ref meta) = self.l2_meta {
                    meta.put_packet(path_owned, epoch, (*arc).clone(), unix_now_secs())
                        .await?;
                }
                Ok(arc)
            })
            .await
    }

    /// Fast existence check for a cached tile across L1 and L3 (`SELECT 1`, zero BLOB transfer).
    pub async fn has_tile(
        &self,
        path: &str,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
    ) -> Result<bool> {
        let key = tile_cache_key(path, epoch, packed_date, is_default);
        if self.l1.contains_tile(&key) {
            return Ok(true);
        }
        if let Some(ref tiles) = self.l3_tiles {
            return tiles
                .has_tile(path.to_owned(), epoch, packed_date, is_default)
                .await;
        }
        Ok(false)
    }

    /// Reads tile JPEG bytes from L1 -> (L3 `tiles.sqlite` ONLY when `mode == CacheMode::Full`).
    pub async fn get_tile(
        &self,
        path: &str,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
    ) -> Result<Option<Arc<Vec<u8>>>> {
        let key = tile_cache_key(path, epoch, packed_date, is_default);
        if let Some(hit) = self.l1.get_tile(&key).await {
            return Ok(Some(hit));
        }

        if let Some(ref tiles) = self.l3_tiles
            && let Some(bytes) = tiles
                .get_tile(path.to_owned(), epoch, packed_date, is_default)
                .await?
        {
            let arc = Arc::new(bytes);
            self.l1.insert_tile(key, Arc::clone(&arc)).await;
            return Ok(Some(arc));
        }

        Ok(None)
    }

    /// Writes tile JPEG bytes to L1 always, and to L3 `tiles.sqlite` ONLY when `mode == CacheMode::Full`.
    pub async fn put_tile(
        &self,
        path: &str,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
        jpeg_bytes: Vec<u8>,
    ) -> Result<()> {
        let key = tile_cache_key(path, epoch, packed_date, is_default);
        let arc = Arc::new(jpeg_bytes);
        self.l1.insert_tile(key, Arc::clone(&arc)).await;

        if let Some(ref tiles) = self.l3_tiles {
            tiles
                .put_tile(
                    path.to_owned(),
                    epoch,
                    packed_date,
                    is_default,
                    (*arc).clone(),
                    unix_now_secs(),
                )
                .await?;
        }
        Ok(())
    }

    /// Single-Flight lookup for a tile payload: L1 -> L3 (if Full) -> `loader`.
    pub async fn get_or_load_tile<F, Fut>(
        &self,
        path: &str,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
        loader: F,
    ) -> Result<Arc<Vec<u8>>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>>>,
    {
        let key = tile_cache_key(path, epoch, packed_date, is_default);
        let path_owned = path.to_owned();
        self.l1
            .try_get_tile_with(key, async move {
                if let Some(ref tiles) = self.l3_tiles
                    && let Some(bytes) = tiles
                        .get_tile(path_owned.clone(), epoch, packed_date, is_default)
                        .await?
                {
                    return Ok(Arc::new(bytes));
                }
                let loaded = loader().await?;
                let arc = Arc::new(loaded);
                if let Some(ref tiles) = self.l3_tiles {
                    tiles
                        .put_tile(
                            path_owned,
                            epoch,
                            packed_date,
                            is_default,
                            (*arc).clone(),
                            unix_now_secs(),
                        )
                        .await?;
                }
                Ok(arc)
            })
            .await
    }

    /// Returns `true` if `url` is currently remembered in the 10-minute 404 negative cache.
    pub async fn is_missing(&self, url: &str) -> bool {
        self.l1.is_missing(url).await
    }

    /// Marks `url` as a confirmed 404 in the 10-minute TTL negative cache.
    pub async fn mark_missing(&self, url: &str) {
        self.l1.mark_missing(url).await;
    }

    /// Flushes all pending asynchronous SQLite writer queues cleanly before shutdown.
    pub async fn flush(&self) -> Result<()> {
        if let Some(ref meta) = self.l2_meta {
            meta.flush().await?;
        }
        if let Some(ref tiles) = self.l3_tiles {
            tiles.flush().await?;
        }
        self.l1.sync_pending().await;
        Ok(())
    }

    /// Returns unified statistics across L1, L2, and L3 caches.
    pub async fn stats(&self) -> Result<CacheStats> {
        let l1 = self.l1.stats().await;
        let l2_meta = match &self.l2_meta {
            Some(store) => Some(store.stats().await?),
            None => None,
        };
        let l3_tiles = match &self.l3_tiles {
            Some(store) => Some(store.stats().await?),
            None => None,
        };
        let total_sqlite_lock_errors = l2_meta.as_ref().map_or(0, |s| s.lock_errors)
            + l3_tiles.as_ref().map_or(0, |s| s.lock_errors);

        Ok(CacheStats {
            mode: self.config.mode,
            dir: self.config.dir.clone(),
            l1,
            l2_meta,
            l3_tiles,
            total_sqlite_lock_errors,
        })
    }

    /// Prunes persistent cache entries down to `max_bytes` (prioritizing L3 tiles if enabled,
    /// otherwise L2 `qp_packets`).
    pub async fn prune(&self, max_bytes: u64) -> Result<PruneReport> {
        if let Some(ref tiles) = self.l3_tiles {
            let res = tiles.prune(max_bytes).await?;
            return Ok(PruneReport {
                deleted_rows: res.deleted_rows,
                reclaimed_bytes: res.reclaimed_bytes,
                remaining_bytes: res.remaining_bytes,
            });
        }
        if let Some(ref meta) = self.l2_meta {
            let res = meta.prune(max_bytes).await?;
            return Ok(PruneReport {
                deleted_rows: res.deleted_rows,
                reclaimed_bytes: res.reclaimed_bytes,
                remaining_bytes: res.remaining_bytes,
            });
        }
        Ok(PruneReport::default())
    }

    /// Loads persisted BBR warm-start state for `proxy_key` from `meta.sqlite` if present and
    /// newer than `max_age_secs`. Returns `None` under `CacheMode::Off` (memory-only) or if stale.
    pub fn load_bbr_state(&self, proxy_key: &str, max_age_secs: i64) -> Option<BbrWarmState> {
        let meta = self.l2_meta.as_ref()?;
        let conn = Connection::open_with_flags(
            meta.path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let _ = conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA query_only=ON;");

        let row = conn
            .query_row(
                "SELECT proxy_key, steady_window, min_rtt_ms, updated_at \
                 FROM egress_bbr_state WHERE proxy_key = ?1",
                params![proxy_key],
                |r| {
                    let key: String = r.get(0)?;
                    let steady_window: i64 = r.get(1)?;
                    let min_rtt_ms: f64 = r.get(2)?;
                    let updated_at: i64 = r.get(3)?;
                    Ok((key, steady_window, min_rtt_ms, updated_at))
                },
            )
            .optional()
            .ok()??;

        let (key, steady_window, min_rtt_ms, updated_at) = row;
        if steady_window <= 0 || !min_rtt_ms.is_finite() || min_rtt_ms <= 0.0 {
            return None;
        }
        let now = unix_now_secs() as i64;
        if max_age_secs <= 0 || now.saturating_sub(updated_at) >= max_age_secs {
            return None;
        }

        Some(BbrWarmState {
            proxy_key: key,
            steady_window: steady_window as usize,
            min_rtt_ms,
            updated_at,
        })
    }

    /// Persists BBR warm-start state for an egress slot into `meta.sqlite`.
    /// No-op (`Ok(())`) under `CacheMode::Off` (memory-only).
    pub fn save_bbr_state(&self, state: &BbrWarmState) -> Result<()> {
        let Some(ref meta) = self.l2_meta else {
            return Ok(());
        };
        let conn = Connection::open_with_flags(
            meta.path(),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| {
            GehiError::io(format!(
                "failed to open meta.sqlite for BBR state write '{}': {e}",
                meta.path().display()
            ))
        })?;
        conn.execute_batch("PRAGMA busy_timeout=5000;")
            .map_err(|e| {
                GehiError::io(format!("failed to set busy_timeout on meta.sqlite: {e}"))
            })?;
        conn.execute_batch(EGRESS_BBR_STATE_SCHEMA).map_err(|e| {
            GehiError::io(format!(
                "failed to ensure egress_bbr_state table in meta.sqlite: {e}"
            ))
        })?;
        conn.execute(
            "INSERT INTO egress_bbr_state (proxy_key, steady_window, min_rtt_ms, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(proxy_key) DO UPDATE SET \
                 steady_window = excluded.steady_window, \
                 min_rtt_ms = excluded.min_rtt_ms, \
                 updated_at = excluded.updated_at",
            params![
                state.proxy_key,
                state.steady_window as i64,
                state.min_rtt_ms,
                state.updated_at,
            ],
        )
        .map_err(|e| GehiError::io(format!("failed to save egress_bbr_state row: {e}")))?;
        Ok(())
    }

    /// Clears cache entries for the requested scope across both memory and SQLite tiers.
    pub async fn clear(&self, scope: CacheClearScope) -> Result<()> {
        match scope {
            CacheClearScope::All => {
                self.l1.invalidate_all();
                if let Some(ref meta) = self.l2_meta {
                    meta.clear_all().await?;
                }
                if let Some(ref tiles) = self.l3_tiles {
                    tiles.clear_all().await?;
                }
            }
            CacheClearScope::DbRoot => {
                self.l1.clear_dbroot();
                if let Some(ref meta) = self.l2_meta {
                    meta.clear_dbroot().await?;
                }
            }
            CacheClearScope::Packets => {
                self.l1.invalidate_packets();
                if let Some(ref meta) = self.l2_meta {
                    meta.clear_packets().await?;
                }
            }
            CacheClearScope::Tiles => {
                self.l1.invalidate_tiles();
                if let Some(ref tiles) = self.l3_tiles {
                    tiles.clear_tiles().await?;
                }
            }
            CacheClearScope::Negative => {
                self.l1.invalidate_negative();
            }
        }
        self.l1.sync_pending().await;
        Ok(())
    }
}

const EGRESS_BBR_STATE_SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS egress_bbr_state (
    proxy_key TEXT PRIMARY KEY,
    steady_window INTEGER NOT NULL,
    min_rtt_ms REAL NOT NULL,
    updated_at INTEGER NOT NULL
);";

fn init_egress_bbr_schema(path: &std::path::Path) -> Result<()> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        GehiError::io(format!(
            "failed to open meta.sqlite for BBR schema init '{}': {e}",
            path.display()
        ))
    })?;
    conn.execute_batch("PRAGMA busy_timeout=5000;")
        .map_err(|e| GehiError::io(format!("failed to set busy_timeout on meta.sqlite: {e}")))?;
    conn.execute_batch(EGRESS_BBR_STATE_SCHEMA).map_err(|e| {
        GehiError::io(format!(
            "failed to initialize egress_bbr_state table in meta.sqlite: {e}"
        ))
    })?;
    Ok(())
}

fn packet_cache_key(path: &str, epoch: u32) -> String {
    format!("qp:{path}:{epoch}")
}

fn tile_cache_key(path: &str, epoch: u32, packed_date: u32, is_default: bool) -> String {
    format!("t:{path}:{epoch}:{packed_date:x}:{}", u8::from(is_default))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_cache_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("GEHI_CACHE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.trim().is_empty()
    {
        return PathBuf::from(local_app_data).join("gehi").join("cache");
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("gehi");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".cache").join("gehi");
    }
    std::env::temp_dir().join("gehi-cache")
}
