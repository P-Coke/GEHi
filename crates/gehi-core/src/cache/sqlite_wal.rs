use crate::error::{GehiError, Result};
use rusqlite::{
    Connection, ErrorCode as SqliteErrorCode, OpenFlags, OptionalExtension, TransactionBehavior,
    params,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, warn};

const WRITER_CHANNEL_CAPACITY: usize = 2048;
const MAX_BATCH_SIZE: usize = 128;
const BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const READ_POOL_SIZE: usize = 4;

/// Which SQLite database schema a `SqliteWalStore` manages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Meta,
    Tiles,
}

/// Raw row returned from `meta.sqlite`'s `dbroots` table.
#[derive(Debug, Clone)]
pub struct DbRootRow {
    pub raw_bytes: Vec<u8>,
    pub last_modified: Option<String>,
    pub fetched_at: u64,
}

/// Persisted per-egress BBR warm-start row stored in `meta.sqlite`'s `egress_bbr_state` table.
#[derive(Debug, Clone, PartialEq)]
pub struct BbrStateRow {
    pub proxy_key: String,
    pub steady_window: usize,
    pub min_rtt_ms: f64,
    pub updated_at: i64,
}

/// Persistent SQLite store statistics.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct WalStoreStats {
    pub entries: u64,
    pub total_bytes: u64,
    pub file_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub writes_committed: u64,
    pub lock_errors: u64,
}

/// Result of pruning rows from a SQLite store.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct StorePruneResult {
    pub deleted_rows: u64,
    pub reclaimed_bytes: u64,
    pub remaining_bytes: u64,
}

enum WriteOp {
    PutDbRoot {
        raw_bytes: Vec<u8>,
        last_modified: Option<String>,
        fetched_at: u64,
    },
    PutPacket {
        path: String,
        epoch: u32,
        data: Vec<u8>,
        updated_at: u64,
    },
    PutTile {
        path: String,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
        data: Vec<u8>,
        accessed_at: u64,
    },
    TouchTile {
        path: String,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
        accessed_at: u64,
    },
    PutBbrState {
        proxy_key: String,
        steady_window: i64,
        min_rtt_ms: f64,
        updated_at: i64,
        reply: Option<std::sync::mpsc::SyncSender<Result<()>>>,
    },
    Flush {
        reply: oneshot::Sender<Result<()>>,
    },
    Prune {
        max_bytes: u64,
        reply: oneshot::Sender<Result<StorePruneResult>>,
    },
    ClearDbRoot {
        reply: oneshot::Sender<Result<()>>,
    },
    ClearPackets {
        reply: oneshot::Sender<Result<()>>,
    },
    ClearTiles {
        reply: oneshot::Sender<Result<()>>,
    },
    ClearAll {
        reply: oneshot::Sender<Result<()>>,
    },
}

/// Zero-lock single-writer WAL SQLite store.
///
/// Architecture:
/// - Writes flow through a bounded `tokio::sync::mpsc::channel(2048)` drained by ONE
///   dedicated OS thread per database, batching up to 128 writes (or every 100ms) inside
///   a single `BEGIN IMMEDIATE ... COMMIT` transaction.
/// - Concurrent reads execute across a small pool of read-only WAL connections without
///   blocking or contending with the writer.
pub struct SqliteWalStore {
    kind: StoreKind,
    path: PathBuf,
    tx: Option<mpsc::Sender<WriteOp>>,
    writer_handle: Option<JoinHandle<()>>,
    readers: Arc<Vec<Mutex<Connection>>>,
    next_reader: Arc<AtomicUsize>,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
    writes_committed: Arc<AtomicU64>,
    lock_errors: Arc<AtomicU64>,
}

impl SqliteWalStore {
    pub fn open(path: PathBuf, kind: StoreKind) -> Result<Self> {
        Self::open_with_limit(path, kind, None)
    }

    pub fn open_with_limit(path: PathBuf, kind: StoreKind, max_bytes: Option<u64>) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                GehiError::io(format!(
                    "failed to create cache directory '{}': {e}",
                    parent.display()
                ))
            })?;
        }

        // Open writer connection synchronously first so PRAGMAs + schema exist before read-only pool opens.
        let writer_conn = open_writer_connection(&path, kind)?;

        // Open read-only connection pool in WAL mode.
        let mut reader_conns = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let conn = open_reader_connection(&path)?;
            reader_conns.push(Mutex::new(conn));
        }

        let (tx, rx) = mpsc::channel::<WriteOp>(WRITER_CHANNEL_CAPACITY);
        let writes_committed = Arc::new(AtomicU64::new(0));
        let lock_errors = Arc::new(AtomicU64::new(0));

        let writer_committed = Arc::clone(&writes_committed);
        let writer_locks = Arc::clone(&lock_errors);
        let thread_name = match kind {
            StoreKind::Meta => "gehi-wal-meta",
            StoreKind::Tiles => "gehi-wal-tiles",
        };

        let writer_handle = std::thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                run_writer_thread(
                    writer_conn,
                    kind,
                    max_bytes,
                    rx,
                    writer_committed,
                    writer_locks,
                );
            })
            .map_err(|e| GehiError::io(format!("failed to spawn SQLite writer thread: {e}")))?;

        Ok(Self {
            kind,
            path,
            tx: Some(tx),
            writer_handle: Some(writer_handle),
            readers: Arc::new(reader_conns),
            next_reader: Arc::new(AtomicUsize::new(0)),
            hits: Arc::new(AtomicU64::new(0)),
            misses: Arc::new(AtomicU64::new(0)),
            writes_committed,
            lock_errors,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lock_errors(&self) -> u64 {
        self.lock_errors.load(Ordering::Relaxed)
    }

    fn sender(&self) -> Result<&mpsc::Sender<WriteOp>> {
        self.tx
            .as_ref()
            .ok_or_else(|| GehiError::io("SQLite WAL writer channel has been shut down"))
    }

    pub async fn put_dbroot(
        &self,
        raw_bytes: Vec<u8>,
        last_modified: Option<String>,
        fetched_at: u64,
    ) -> Result<()> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        self.sender()?
            .send(WriteOp::PutDbRoot {
                raw_bytes,
                last_modified,
                fetched_at,
            })
            .await
            .map_err(|_| GehiError::io("SQLite meta writer thread exited unexpectedly"))
    }

    pub fn get_bbr_state_sync(&self, proxy_key: &str) -> Result<Option<BbrStateRow>> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        let idx = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        let conn = self.readers[idx]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
            .map_err(|e| classify_sqlite_err(e, &self.lock_errors, "get_bbr_state"))?;

        Ok(
            row.and_then(|(key, steady_window, min_rtt_ms, updated_at)| {
                if steady_window <= 0 || !min_rtt_ms.is_finite() || min_rtt_ms <= 0.0 {
                    return None;
                }
                Some(BbrStateRow {
                    proxy_key: key,
                    steady_window: steady_window as usize,
                    min_rtt_ms,
                    updated_at,
                })
            }),
        )
    }

    /// Persists BBR warm-start state through the single-writer actor and waits for durable commit.
    pub fn put_bbr_state_sync(&self, row: &BbrStateRow) -> Result<()> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let op = WriteOp::PutBbrState {
            proxy_key: row.proxy_key.clone(),
            steady_window: row.steady_window as i64,
            min_rtt_ms: row.min_rtt_ms,
            updated_at: row.updated_at,
            reply: Some(reply_tx),
        };
        let sender = self.sender()?;
        match sender.try_send(op) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(op)) => {
                // Avoid calling blocking_send from an active Tokio runtime thread; retry briefly.
                let mut pending = op;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    match sender.try_send(pending) {
                        Ok(()) => break,
                        Err(mpsc::error::TrySendError::Full(returned)) => {
                            if std::time::Instant::now() >= deadline {
                                return Err(GehiError::io(
                                    "SQLite meta writer channel remained full while saving BBR state",
                                ));
                            }
                            pending = returned;
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            return Err(GehiError::io(
                                "SQLite meta writer thread exited unexpectedly",
                            ));
                        }
                    }
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(GehiError::io(
                    "SQLite meta writer thread exited unexpectedly",
                ));
            }
        }

        reply_rx.recv().map_err(|_| {
            GehiError::io("SQLite meta writer thread exited before acknowledging BBR state")
        })?
    }

    /// Non-blocking enqueue of BBR warm-start state onto the single-writer actor (flushed on next batch or `flush()`).
    pub fn enqueue_bbr_state(&self, row: &BbrStateRow) -> Result<()> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        let op = WriteOp::PutBbrState {
            proxy_key: row.proxy_key.clone(),
            steady_window: row.steady_window as i64,
            min_rtt_ms: row.min_rtt_ms,
            updated_at: row.updated_at,
            reply: None,
        };
        match self.sender()?.try_send(op) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    "SQLite meta writer channel full; dropping non-critical BBR warm-start update"
                );
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(GehiError::io(
                "SQLite meta writer thread exited unexpectedly",
            )),
        }
    }

    pub async fn get_dbroot(&self) -> Result<Option<DbRootRow>> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        let readers = Arc::clone(&self.readers);
        let next_reader = Arc::clone(&self.next_reader);
        let hits = Arc::clone(&self.hits);
        let misses = Arc::clone(&self.misses);
        let lock_errors = Arc::clone(&self.lock_errors);

        tokio::task::spawn_blocking(move || {
            let idx = next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
            let conn = readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let row = conn
                .query_row(
                    "SELECT raw_bytes, last_modified, fetched_at FROM dbroots WHERE id = 1",
                    [],
                    |r| {
                        Ok(DbRootRow {
                            raw_bytes: r.get(0)?,
                            last_modified: r.get(1)?,
                            fetched_at: r.get::<_, i64>(2)?.max(0) as u64,
                        })
                    },
                )
                .optional()
                .map_err(|e| classify_sqlite_err(e, &lock_errors, "get_dbroot"))?;

            if row.is_some() {
                hits.fetch_add(1, Ordering::Relaxed);
            } else {
                misses.fetch_add(1, Ordering::Relaxed);
            }
            Ok(row)
        })
        .await
        .map_err(|e| GehiError::io(format!("SQLite read task join error: {e}")))?
    }

    pub async fn put_packet(
        &self,
        path: String,
        epoch: u32,
        data: Vec<u8>,
        updated_at: u64,
    ) -> Result<()> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        self.sender()?
            .send(WriteOp::PutPacket {
                path,
                epoch,
                data,
                updated_at,
            })
            .await
            .map_err(|_| GehiError::io("SQLite meta writer thread exited unexpectedly"))
    }

    pub async fn get_packet(&self, path: String, epoch: u32) -> Result<Option<Vec<u8>>> {
        debug_assert_eq!(self.kind, StoreKind::Meta);
        let readers = Arc::clone(&self.readers);
        let next_reader = Arc::clone(&self.next_reader);
        let hits = Arc::clone(&self.hits);
        let misses = Arc::clone(&self.misses);
        let lock_errors = Arc::clone(&self.lock_errors);

        tokio::task::spawn_blocking(move || {
            let idx = next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
            let conn = readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let data = conn
                .query_row(
                    "SELECT data FROM qp_packets WHERE path = ?1 AND epoch = ?2",
                    params![path, i64::from(epoch)],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()
                .map_err(|e| classify_sqlite_err(e, &lock_errors, "get_packet"))?;

            if data.is_some() {
                hits.fetch_add(1, Ordering::Relaxed);
            } else {
                misses.fetch_add(1, Ordering::Relaxed);
            }
            Ok(data)
        })
        .await
        .map_err(|e| GehiError::io(format!("SQLite read task join error: {e}")))?
    }

    pub async fn put_tile(
        &self,
        path: String,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
        data: Vec<u8>,
        accessed_at: u64,
    ) -> Result<()> {
        debug_assert_eq!(self.kind, StoreKind::Tiles);
        self.sender()?
            .send(WriteOp::PutTile {
                path,
                epoch,
                packed_date,
                is_default,
                data,
                accessed_at,
            })
            .await
            .map_err(|_| GehiError::io("SQLite tile writer thread exited unexpectedly"))
    }

    pub async fn has_tile(
        &self,
        path: String,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
    ) -> Result<bool> {
        debug_assert_eq!(self.kind, StoreKind::Tiles);
        let readers = Arc::clone(&self.readers);
        let next_reader = Arc::clone(&self.next_reader);
        let lock_errors = Arc::clone(&self.lock_errors);

        tokio::task::spawn_blocking(move || {
            let idx = next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
            let conn = readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let exists = conn
                .query_row(
                    "SELECT 1 FROM tiles WHERE path = ?1 AND epoch = ?2 AND packed_date = ?3 AND is_default = ?4 LIMIT 1",
                    params![path, i64::from(epoch), i64::from(packed_date), i64::from(is_default)],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(|e| classify_sqlite_err(e, &lock_errors, "has_tile"))?
                .is_some();
            Ok(exists)
        })
        .await
        .map_err(|e| GehiError::io(format!("SQLite read task join error: {e}")))?
    }

    pub async fn get_tile(
        &self,
        path: String,
        epoch: u32,
        packed_date: u32,
        is_default: bool,
    ) -> Result<Option<Vec<u8>>> {
        debug_assert_eq!(self.kind, StoreKind::Tiles);
        let readers = Arc::clone(&self.readers);
        let next_reader = Arc::clone(&self.next_reader);
        let hits = Arc::clone(&self.hits);
        let misses = Arc::clone(&self.misses);
        let lock_errors = Arc::clone(&self.lock_errors);
        let touch_tx = self.tx.clone();
        let touch_path = path.clone();

        let data = tokio::task::spawn_blocking(move || {
            let idx = next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
            let conn = readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let data = conn
                .query_row(
                    "SELECT data FROM tiles WHERE path = ?1 AND epoch = ?2 AND packed_date = ?3 AND is_default = ?4",
                    params![path, i64::from(epoch), i64::from(packed_date), i64::from(is_default)],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()
                .map_err(|e| classify_sqlite_err(e, &lock_errors, "get_tile"))?;

            if data.is_some() {
                hits.fetch_add(1, Ordering::Relaxed);
            } else {
                misses.fetch_add(1, Ordering::Relaxed);
            }
            Ok::<Option<Vec<u8>>, GehiError>(data)
        })
        .await
        .map_err(|e| GehiError::io(format!("SQLite read task join error: {e}")))??;

        if data.is_some()
            && let Some(ref tx) = touch_tx
        {
            let accessed_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = tx.try_send(WriteOp::TouchTile {
                path: touch_path,
                epoch,
                packed_date,
                is_default,
                accessed_at,
            });
        }

        Ok(data)
    }

    /// Flushes all queued writes into SQLite and waits for transaction commit.
    pub async fn flush(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender()?
            .send(WriteOp::Flush { reply: reply_tx })
            .await
            .map_err(|_| GehiError::io("SQLite writer thread exited before flush"))?;
        reply_rx
            .await
            .map_err(|_| GehiError::io("SQLite writer dropped flush reply"))?
    }

    /// Evicts oldest rows until stored payload bytes are `<= max_bytes`.
    pub async fn prune(&self, max_bytes: u64) -> Result<StorePruneResult> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender()?
            .send(WriteOp::Prune {
                max_bytes,
                reply: reply_tx,
            })
            .await
            .map_err(|_| GehiError::io("SQLite writer thread exited before prune"))?;
        reply_rx
            .await
            .map_err(|_| GehiError::io("SQLite writer dropped prune reply"))?
    }

    pub async fn clear_dbroot(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender()?
            .send(WriteOp::ClearDbRoot { reply: reply_tx })
            .await
            .map_err(|_| GehiError::io("SQLite writer thread exited before clear_dbroot"))?;
        reply_rx
            .await
            .map_err(|_| GehiError::io("SQLite writer dropped clear_dbroot reply"))?
    }

    pub async fn clear_packets(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender()?
            .send(WriteOp::ClearPackets { reply: reply_tx })
            .await
            .map_err(|_| GehiError::io("SQLite writer thread exited before clear_packets"))?;
        reply_rx
            .await
            .map_err(|_| GehiError::io("SQLite writer dropped clear_packets reply"))?
    }

    pub async fn clear_tiles(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender()?
            .send(WriteOp::ClearTiles { reply: reply_tx })
            .await
            .map_err(|_| GehiError::io("SQLite writer thread exited before clear_tiles"))?;
        reply_rx
            .await
            .map_err(|_| GehiError::io("SQLite writer dropped clear_tiles reply"))?
    }

    pub async fn clear_all(&self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender()?
            .send(WriteOp::ClearAll { reply: reply_tx })
            .await
            .map_err(|_| GehiError::io("SQLite writer thread exited before clear_all"))?;
        reply_rx
            .await
            .map_err(|_| GehiError::io("SQLite writer dropped clear_all reply"))?
    }

    pub async fn stats(&self) -> Result<WalStoreStats> {
        let readers = Arc::clone(&self.readers);
        let next_reader = Arc::clone(&self.next_reader);
        let kind = self.kind;
        let path = self.path.clone();
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let writes_committed = self.writes_committed.load(Ordering::Relaxed);
        let lock_errors = Arc::clone(&self.lock_errors);

        tokio::task::spawn_blocking(move || {
            let idx = next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
            let conn = readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let (entries, total_bytes): (u64, u64) = match kind {
                StoreKind::Meta => {
                    let (qp_cnt, qp_bytes): (i64, i64) = conn
                        .query_row(
                            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM qp_packets",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .map_err(|e| classify_sqlite_err(e, &lock_errors, "stats_meta_qp"))?;
                    let (db_cnt, db_bytes): (i64, i64) = conn
                        .query_row(
                            "SELECT COUNT(*), COALESCE(SUM(LENGTH(raw_bytes)), 0) FROM dbroots",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .map_err(|e| classify_sqlite_err(e, &lock_errors, "stats_meta_dbroot"))?;
                    (
                        (qp_cnt + db_cnt).max(0) as u64,
                        (qp_bytes + db_bytes).max(0) as u64,
                    )
                }
                StoreKind::Tiles => {
                    let (cnt, bytes): (i64, i64) = conn
                        .query_row(
                            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM tiles",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .map_err(|e| classify_sqlite_err(e, &lock_errors, "stats_tiles"))?;
                    (cnt.max(0) as u64, bytes.max(0) as u64)
                }
            };

            let file_bytes = sqlite_disk_bytes(&path);

            Ok(WalStoreStats {
                entries,
                total_bytes,
                file_bytes,
                hits,
                misses,
                writes_committed,
                lock_errors: lock_errors.load(Ordering::Relaxed),
            })
        })
        .await
        .map_err(|e| GehiError::io(format!("SQLite stats task join error: {e}")))?
    }
}

impl Drop for SqliteWalStore {
    fn drop(&mut self) {
        // Closing the channel signals the writer thread to commit any remaining batch and exit.
        self.tx.take();
        if let Some(handle) = self.writer_handle.take() {
            // Never block a Tokio runtime worker thread inside Drop; let the dedicated writer
            // OS thread finish its final drain and exit asynchronously if inside Tokio.
            if tokio::runtime::Handle::try_current().is_err() {
                let _ = handle.join();
            }
        }
    }
}

fn open_writer_connection(path: &Path, kind: StoreKind) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| GehiError::io(format!("failed to open SQLite '{}': {e}", path.display())))?;

    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA mmap_size=268435456;
         PRAGMA busy_timeout=5000;",
    )
    .map_err(|e| GehiError::io(format!("failed to apply SQLite WAL pragmas: {e}")))?;

    match kind {
        StoreKind::Meta => {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS dbroots (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    raw_bytes BLOB NOT NULL,
                    last_modified TEXT,
                    fetched_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS qp_packets (
                    path TEXT NOT NULL,
                    epoch INTEGER NOT NULL,
                    data BLOB NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (path, epoch)
                );
                CREATE INDEX IF NOT EXISTS idx_qp_updated ON qp_packets(updated_at);
                CREATE TABLE IF NOT EXISTS egress_bbr_state (
                    proxy_key TEXT PRIMARY KEY,
                    steady_window INTEGER NOT NULL,
                    min_rtt_ms REAL NOT NULL,
                    updated_at INTEGER NOT NULL
                );",
            )
            .map_err(|e| GehiError::io(format!("failed to initialize meta.sqlite schema: {e}")))?;
        }
        StoreKind::Tiles => {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS tiles (
                    path TEXT NOT NULL,
                    epoch INTEGER NOT NULL,
                    packed_date INTEGER NOT NULL,
                    is_default INTEGER NOT NULL,
                    data BLOB NOT NULL,
                    size_bytes INTEGER NOT NULL,
                    accessed_at INTEGER NOT NULL,
                    PRIMARY KEY (path, epoch, packed_date, is_default)
                );
                CREATE INDEX IF NOT EXISTS idx_tiles_accessed ON tiles(accessed_at);",
            )
            .map_err(|e| GehiError::io(format!("failed to initialize tiles.sqlite schema: {e}")))?;
        }
    }

    Ok(conn)
}

fn open_reader_connection(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        GehiError::io(format!(
            "failed to open read-only SQLite '{}': {e}",
            path.display()
        ))
    })?;

    conn.execute_batch(
        "PRAGMA temp_store=MEMORY;
         PRAGMA mmap_size=268435456;
         PRAGMA busy_timeout=5000;
         PRAGMA query_only=ON;",
    )
    .map_err(|e| GehiError::io(format!("failed to apply read-only SQLite pragmas: {e}")))?;

    Ok(conn)
}

fn run_writer_thread(
    mut conn: Connection,
    kind: StoreKind,
    max_bytes: Option<u64>,
    mut rx: mpsc::Receiver<WriteOp>,
    writes_committed: Arc<AtomicU64>,
    lock_errors: Arc<AtomicU64>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!("failed to create SQLite writer event loop: {e}");
            return;
        }
    };

    let auto_prune_limit = if kind == StoreKind::Tiles {
        max_bytes.filter(|&b| b > 0)
    } else {
        None
    };
    let auto_prune_byte_threshold = auto_prune_limit
        .map(|limit| (limit / 16).clamp(64 * 1024, 16 * 1024 * 1024))
        .unwrap_or(u64::MAX);

    rt.block_on(async move {
        let mut pending: Vec<WriteOp> = Vec::with_capacity(MAX_BATCH_SIZE);
        let mut tile_bytes_since_prune = 0u64;
        let mut tile_writes_since_prune = 0u64;

        loop {
            // Wait for the first operation in a batch.
            let first = match rx.recv().await {
                Some(op) => op,
                None => break,
            };

            if is_control_op(&first) {
                if !pending.is_empty() {
                    let _ = commit_batch(&mut conn, &mut pending, &writes_committed, &lock_errors);
                }
                handle_control_op(&mut conn, kind, first, &lock_errors);
                continue;
            }

            pending.push(first);
            let deadline = tokio::time::Instant::now() + BATCH_FLUSH_INTERVAL;
            let mut deferred_control: Option<WriteOp> = None;

            // Accumulate up to MAX_BATCH_SIZE writes or until 100ms elapses.
            while pending.len() < MAX_BATCH_SIZE {
                // Drain immediately available items without timer overhead.
                match rx.try_recv() {
                    Ok(op) => {
                        if is_control_op(&op) {
                            deferred_control = Some(op);
                            break;
                        }
                        pending.push(op);
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }

                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Some(op)) => {
                        if is_control_op(&op) {
                            deferred_control = Some(op);
                            break;
                        }
                        pending.push(op);
                    }
                    Ok(None) => break,
                    Err(_) => break, // 100ms batch window elapsed
                }
            }

            if !pending.is_empty() {
                let (batch_tile_writes, batch_tile_bytes) = pending.iter().fold((0u64, 0u64), |acc, op| {
                    if let WriteOp::PutTile { data, .. } = op {
                        (acc.0 + 1, acc.1.saturating_add(data.len() as u64))
                    } else {
                        acc
                    }
                });

                match commit_batch(&mut conn, &mut pending, &writes_committed, &lock_errors) {
                    Ok(()) => {
                        if let Some(limit) = auto_prune_limit
                            && batch_tile_writes > 0
                        {
                            tile_writes_since_prune += batch_tile_writes;
                            tile_bytes_since_prune =
                                tile_bytes_since_prune.saturating_add(batch_tile_bytes);
                            if tile_bytes_since_prune >= auto_prune_byte_threshold
                                || tile_writes_since_prune >= 64
                            {
                                tile_writes_since_prune = 0;
                                tile_bytes_since_prune = 0;
                                if let Err(err) =
                                    execute_prune(&mut conn, kind, limit, &lock_errors)
                                {
                                    warn!(error = %err, "SQLite automatic tile cache prune failed");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, pending_ops = pending.len(), "SQLite WAL batch commit failed; retaining batch for retry");
                        if pending.len() > MAX_BATCH_SIZE * 8 {
                            let drop_count = pending.len() - MAX_BATCH_SIZE * 4;
                            pending.drain(0..drop_count);
                        }
                    }
                }
            }

            if let Some(ctrl) = deferred_control {
                handle_control_op(&mut conn, kind, ctrl, &lock_errors);
            }
        }

        // Final drain on shutdown.
        if !pending.is_empty() {
            let _ = commit_batch(&mut conn, &mut pending, &writes_committed, &lock_errors);
        }
        debug!(?kind, "SQLite WAL writer thread exiting cleanly");
    });
}

fn is_control_op(op: &WriteOp) -> bool {
    matches!(
        op,
        WriteOp::PutBbrState { reply: Some(_), .. }
            | WriteOp::Flush { .. }
            | WriteOp::Prune { .. }
            | WriteOp::ClearDbRoot { .. }
            | WriteOp::ClearPackets { .. }
            | WriteOp::ClearTiles { .. }
            | WriteOp::ClearAll { .. }
    )
}

fn commit_batch(
    conn: &mut Connection,
    batch: &mut Vec<WriteOp>,
    writes_committed: &AtomicU64,
    lock_errors: &AtomicU64,
) -> Result<()> {
    let count = batch.len() as u64;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| classify_sqlite_err(e, lock_errors, "begin_tx"))?;

    {
        let mut stmt_dbroot: Option<rusqlite::Statement<'_>> = None;
        let mut stmt_packet: Option<rusqlite::Statement<'_>> = None;
        let mut stmt_tile: Option<rusqlite::Statement<'_>> = None;
        let mut stmt_touch_tile: Option<rusqlite::Statement<'_>> = None;
        let mut stmt_bbr: Option<rusqlite::Statement<'_>> = None;

        for op in batch.iter() {
            match op {
                WriteOp::PutDbRoot {
                    raw_bytes,
                    last_modified,
                    fetched_at,
                } => {
                    let stmt = match stmt_dbroot.as_mut() {
                        Some(s) => s,
                        None => stmt_dbroot.insert(
                            tx.prepare(
                                "INSERT OR REPLACE INTO dbroots (id, raw_bytes, last_modified, fetched_at)
                                 VALUES (1, ?1, ?2, ?3)",
                            )
                            .map_err(|e| classify_sqlite_err(e, lock_errors, "prep_dbroot"))?,
                        ),
                    };
                    stmt.execute(params![raw_bytes, last_modified, *fetched_at as i64])
                        .map_err(|e| classify_sqlite_err(e, lock_errors, "exec_dbroot"))?;
                }
                WriteOp::PutPacket {
                    path,
                    epoch,
                    data,
                    updated_at,
                } => {
                    let stmt = match stmt_packet.as_mut() {
                        Some(s) => s,
                        None => stmt_packet.insert(
                            tx.prepare(
                                "INSERT OR REPLACE INTO qp_packets (path, epoch, data, size_bytes, updated_at)
                                 VALUES (?1, ?2, ?3, ?4, ?5)",
                            )
                            .map_err(|e| classify_sqlite_err(e, lock_errors, "prep_packet"))?,
                        ),
                    };
                    let size_bytes = data.len() as i64;
                    stmt.execute(params![
                        path,
                        i64::from(*epoch),
                        data,
                        size_bytes,
                        *updated_at as i64
                    ])
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "exec_packet"))?;
                }
                WriteOp::PutTile {
                    path,
                    epoch,
                    packed_date,
                    is_default,
                    data,
                    accessed_at,
                } => {
                    let stmt = match stmt_tile.as_mut() {
                        Some(s) => s,
                        None => stmt_tile.insert(
                            tx.prepare(
                                "INSERT OR REPLACE INTO tiles (path, epoch, packed_date, is_default, data, size_bytes, accessed_at)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                            )
                            .map_err(|e| classify_sqlite_err(e, lock_errors, "prep_tile"))?,
                        ),
                    };
                    let size_bytes = data.len() as i64;
                    stmt.execute(params![
                        path,
                        i64::from(*epoch),
                        i64::from(*packed_date),
                        i64::from(*is_default),
                        data,
                        size_bytes,
                        *accessed_at as i64
                    ])
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "exec_tile"))?;
                }
                WriteOp::TouchTile {
                    path,
                    epoch,
                    packed_date,
                    is_default,
                    accessed_at,
                } => {
                    let stmt = match stmt_touch_tile.as_mut() {
                        Some(s) => s,
                        None => stmt_touch_tile.insert(
                            tx.prepare(
                                "UPDATE tiles SET accessed_at = ?1
                                 WHERE path = ?2 AND epoch = ?3 AND packed_date = ?4 AND is_default = ?5",
                            )
                            .map_err(|e| classify_sqlite_err(e, lock_errors, "prep_touch_tile"))?,
                        ),
                    };
                    stmt.execute(params![
                        *accessed_at as i64,
                        path,
                        i64::from(*epoch),
                        i64::from(*packed_date),
                        i64::from(*is_default),
                    ])
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "exec_touch_tile"))?;
                }
                WriteOp::PutBbrState {
                    proxy_key,
                    steady_window,
                    min_rtt_ms,
                    updated_at,
                    ..
                } => {
                    let stmt = match stmt_bbr.as_mut() {
                        Some(s) => s,
                        None => stmt_bbr.insert(
                            tx.prepare(
                                "INSERT INTO egress_bbr_state (proxy_key, steady_window, min_rtt_ms, updated_at)
                                 VALUES (?1, ?2, ?3, ?4)
                                 ON CONFLICT(proxy_key) DO UPDATE SET
                                     steady_window = excluded.steady_window,
                                     min_rtt_ms = excluded.min_rtt_ms,
                                     updated_at = excluded.updated_at",
                            )
                            .map_err(|e| classify_sqlite_err(e, lock_errors, "prep_bbr_state"))?,
                        ),
                    };
                    stmt.execute(params![proxy_key, *steady_window, *min_rtt_ms, *updated_at])
                        .map_err(|e| classify_sqlite_err(e, lock_errors, "exec_bbr_state"))?;
                }
                _ => {}
            }
        }
    }

    tx.commit()
        .map_err(|e| classify_sqlite_err(e, lock_errors, "commit_tx"))?;
    batch.clear();
    writes_committed.fetch_add(count, Ordering::Relaxed);
    Ok(())
}

fn handle_control_op(conn: &mut Connection, kind: StoreKind, op: WriteOp, lock_errors: &AtomicU64) {
    match op {
        WriteOp::PutBbrState {
            proxy_key,
            steady_window,
            min_rtt_ms,
            updated_at,
            reply,
        } => {
            let res = if kind == StoreKind::Meta {
                conn.execute(
                    "INSERT INTO egress_bbr_state (proxy_key, steady_window, min_rtt_ms, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(proxy_key) DO UPDATE SET
                         steady_window = excluded.steady_window,
                         min_rtt_ms = excluded.min_rtt_ms,
                         updated_at = excluded.updated_at",
                    params![proxy_key, steady_window, min_rtt_ms, updated_at],
                )
                .map(|_| ())
                .map_err(|e| classify_sqlite_err(e, lock_errors, "put_bbr_state_sync"))
            } else {
                Ok(())
            };
            if let Some(tx) = reply {
                let _ = tx.send(res);
            }
        }
        WriteOp::Flush { reply } => {
            // Pending batch was already committed before calling handle_control_op.
            let _ = reply.send(Ok(()));
        }
        WriteOp::Prune { max_bytes, reply } => {
            let res = execute_prune(conn, kind, max_bytes, lock_errors);
            let _ = reply.send(res);
        }
        WriteOp::ClearDbRoot { reply } => {
            let res = if kind == StoreKind::Meta {
                conn.execute("DELETE FROM dbroots", [])
                    .map(|_| ())
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "clear_dbroot"))
            } else {
                Ok(())
            };
            let _ = reply.send(res);
        }
        WriteOp::ClearPackets { reply } => {
            let res = if kind == StoreKind::Meta {
                conn.execute("DELETE FROM qp_packets", [])
                    .map(|_| ())
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "clear_packets"))
            } else {
                Ok(())
            };
            let _ = reply.send(res);
        }
        WriteOp::ClearTiles { reply } => {
            let res = if kind == StoreKind::Tiles {
                conn.execute("DELETE FROM tiles", [])
                    .map(|_| ())
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "clear_tiles"))
            } else {
                Ok(())
            };
            let _ = reply.send(res);
        }
        WriteOp::ClearAll { reply } => {
            let res = match kind {
                StoreKind::Meta => conn
                    .execute_batch("DELETE FROM dbroots; DELETE FROM qp_packets;")
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "clear_all_meta")),
                StoreKind::Tiles => conn
                    .execute("DELETE FROM tiles", [])
                    .map(|_| ())
                    .map_err(|e| classify_sqlite_err(e, lock_errors, "clear_all_tiles")),
            };
            let _ = reply.send(res);
        }
        _ => {}
    }
}

fn execute_prune(
    conn: &mut Connection,
    kind: StoreKind,
    max_bytes: u64,
    lock_errors: &AtomicU64,
) -> Result<StorePruneResult> {
    let (table, order_col) = match kind {
        StoreKind::Meta => ("qp_packets", "updated_at"),
        StoreKind::Tiles => ("tiles", "accessed_at"),
    };

    let current_bytes: i64 = conn
        .query_row(
            &format!("SELECT COALESCE(SUM(size_bytes), 0) FROM {table}"),
            [],
            |r| r.get(0),
        )
        .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_sum"))?;
    let mut remaining = current_bytes.max(0) as u64;

    if remaining <= max_bytes {
        return Ok(StorePruneResult {
            deleted_rows: 0,
            reclaimed_bytes: 0,
            remaining_bytes: remaining,
        });
    }

    let mut deleted_rows = 0u64;
    let mut reclaimed_bytes = 0u64;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_begin"))?;

    let mut victims: Vec<(i64, u64)> = Vec::new();
    {
        let mut stmt = tx
            .prepare(&format!(
                "SELECT rowid, size_bytes FROM {table} ORDER BY {order_col} ASC, rowid ASC"
            ))
            .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_select"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
            })
            .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_query"))?;
        for row in rows {
            let (rowid, sz) = row.map_err(|e| classify_sqlite_err(e, lock_errors, "prune_row"))?;
            victims.push((rowid, sz));
            remaining = remaining.saturating_sub(sz);
            reclaimed_bytes += sz;
            deleted_rows += 1;
            if remaining <= max_bytes {
                break;
            }
        }
    }

    {
        let mut del = tx
            .prepare(&format!("DELETE FROM {table} WHERE rowid = ?1"))
            .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_delete_prep"))?;
        for (rowid, _) in victims {
            del.execute(params![rowid])
                .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_delete_exec"))?;
        }
    }

    tx.commit()
        .map_err(|e| classify_sqlite_err(e, lock_errors, "prune_commit"))?;

    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");

    Ok(StorePruneResult {
        deleted_rows,
        reclaimed_bytes,
        remaining_bytes: remaining,
    })
}

fn classify_sqlite_err(err: rusqlite::Error, lock_errors: &AtomicU64, op: &str) -> GehiError {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = &err
        && matches!(
            ffi_err.code,
            SqliteErrorCode::DatabaseBusy | SqliteErrorCode::DatabaseLocked
        )
    {
        lock_errors.fetch_add(1, Ordering::Relaxed);
    }
    GehiError::io(format!("SQLite WAL error during {op}: {err}"))
}

fn sqlite_disk_bytes(path: &Path) -> u64 {
    let mut total = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    total += std::fs::metadata(PathBuf::from(wal))
        .map(|m| m.len())
        .unwrap_or(0);
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    total += std::fs::metadata(PathBuf::from(shm))
        .map(|m| m.len())
        .unwrap_or(0);
    total
}
