from __future__ import annotations

from contextlib import contextmanager
from pathlib import Path
import sqlite3


CATALOG_SCHEMA = """
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA foreign_keys=ON;

CREATE TABLE IF NOT EXISTS pack_files(
    pack_id INTEGER PRIMARY KEY AUTOINCREMENT,
    object_type TEXT NOT NULL,
    zoom_group TEXT NOT NULL,
    pack_name TEXT NOT NULL,
    relative_path TEXT NOT NULL UNIQUE,
    soft_limit_bytes INTEGER NOT NULL,
    used_bytes INTEGER NOT NULL DEFAULT 0,
    object_count INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'active',
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS object_entries(
    object_id TEXT PRIMARY KEY,
    object_type TEXT NOT NULL,
    zoom_group TEXT NOT NULL,
    payload_encoding TEXT NOT NULL,
    payload_codec TEXT NOT NULL,
    source_url TEXT NOT NULL DEFAULT '',
    source_kind TEXT NOT NULL DEFAULT '',
    pack_id INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY(pack_id) REFERENCES pack_files(pack_id)
);

CREATE INDEX IF NOT EXISTS idx_object_entries_pack_id ON object_entries(pack_id);
CREATE INDEX IF NOT EXISTS idx_object_entries_zoom_group ON object_entries(zoom_group);
CREATE INDEX IF NOT EXISTS idx_object_entries_type_zoom ON object_entries(object_type, zoom_group);
CREATE INDEX IF NOT EXISTS idx_object_entries_type_source_url ON object_entries(object_type, source_url);

CREATE TABLE IF NOT EXISTS tile_entries(
    tile_entry_id INTEGER PRIMARY KEY AUTOINCREMENT,
    zoom INTEGER NOT NULL,
    tile_path TEXT NOT NULL,
    actual_date TEXT NOT NULL,
    provider_name TEXT NOT NULL DEFAULT 'google_earth',
    object_id TEXT NOT NULL,
    image_format TEXT NOT NULL DEFAULT '',
    pixel_width INTEGER NOT NULL DEFAULT 0,
    pixel_height INTEGER NOT NULL DEFAULT 0,
    source_url TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE(zoom, tile_path, actual_date, object_id),
    FOREIGN KEY(object_id) REFERENCES object_entries(object_id)
);

CREATE INDEX IF NOT EXISTS idx_tile_entries_lookup ON tile_entries(zoom, tile_path, actual_date);
CREATE INDEX IF NOT EXISTS idx_tile_entries_object ON tile_entries(object_id);

CREATE TABLE IF NOT EXISTS tile_sample_hits(
    sample_id TEXT NOT NULL,
    zoom INTEGER NOT NULL,
    tile_path TEXT NOT NULL,
    actual_date TEXT NOT NULL,
    object_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY(sample_id, zoom, tile_path, actual_date, object_id),
    FOREIGN KEY(object_id) REFERENCES object_entries(object_id)
);

CREATE INDEX IF NOT EXISTS idx_tile_sample_hits_lookup ON tile_sample_hits(sample_id, zoom, actual_date);
"""


METADATA_SCHEMA = """
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA foreign_keys=ON;

CREATE TABLE IF NOT EXISTS tile_metadata_cache(
    zoom INTEGER NOT NULL,
    tile_path TEXT NOT NULL,
    candidates_json TEXT NOT NULL DEFAULT '[]',
    has_node INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY(zoom, tile_path)
);

CREATE INDEX IF NOT EXISTS idx_tile_metadata_cache_zoom ON tile_metadata_cache(zoom);

CREATE TABLE IF NOT EXISTS sample_zoom_tile_cache(
    sample_id TEXT NOT NULL,
    zoom INTEGER NOT NULL,
    tile_paths_json TEXT NOT NULL DEFAULT '[]',
    total_tiles INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY(sample_id, zoom)
);

CREATE INDEX IF NOT EXISTS idx_sample_zoom_tile_cache_zoom ON sample_zoom_tile_cache(zoom);

CREATE TABLE IF NOT EXISTS fetch_leases(
    source_url TEXT PRIMARY KEY,
    object_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    expires_at REAL NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_fetch_leases_expiry ON fetch_leases(expires_at);
"""


def _connect(path: Path) -> sqlite3.Connection:
    path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(path)
    conn.row_factory = sqlite3.Row
    return conn


def initialize_catalog(path: Path) -> None:
    with _connect(path) as conn:
        conn.executescript(CATALOG_SCHEMA)


def initialize_metadata(path: Path) -> None:
    with _connect(path) as conn:
        conn.executescript(METADATA_SCHEMA)


@contextmanager
def catalog_session(path: Path):
    conn = _connect(path)
    try:
        yield conn
        conn.commit()
    finally:
        conn.close()


@contextmanager
def metadata_session(path: Path):
    conn = _connect(path)
    try:
        yield conn
        conn.commit()
    finally:
        conn.close()
