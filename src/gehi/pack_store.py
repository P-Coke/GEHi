from __future__ import annotations

from dataclasses import dataclass
import hashlib
from pathlib import Path
import sqlite3
import time


@dataclass(frozen=True)
class StoredObject:
    object_id: str
    pack_id: int
    offset: int
    length: int
    sha256: str


@dataclass(frozen=True)
class PackWriteRequest:
    object_type: str
    zoom_group: str
    payload: bytes
    payload_encoding: str
    payload_codec: str
    source_url: str
    source_kind: str


class PackStore:
    def __init__(self, *, pack_root: Path, soft_limit_mb: int) -> None:
        self.pack_root = pack_root
        self.soft_limit_bytes = int(soft_limit_mb) * 1024 * 1024

    def _pack_dir(self, object_type: str, zoom_group: str) -> Path:
        if object_type == "tile":
            return self.pack_root / "tile" / zoom_group
        return self.pack_root / object_type

    def _pack_file_name(self, object_type: str, zoom_group: str, index: int) -> str:
        if object_type == "tile":
            return f"tile_{zoom_group}_{index:04d}.pack"
        return f"{object_type}_{index:04d}.pack"

    def _ensure_active_pack(self, conn: sqlite3.Connection, object_type: str, zoom_group: str, size_bytes: int) -> sqlite3.Row:
        row = conn.execute(
            """
            SELECT * FROM pack_files
            WHERE object_type=? AND zoom_group=? AND status='active'
            ORDER BY pack_id DESC
            LIMIT 1
            """,
            (object_type, zoom_group),
        ).fetchone()
        if row is not None and int(row["used_bytes"]) + size_bytes <= int(row["soft_limit_bytes"]):
            return row
        if row is not None:
            conn.execute("UPDATE pack_files SET status='sealed', updated_at=CURRENT_TIMESTAMP WHERE pack_id=?", (row["pack_id"],))
        next_index = int(
            conn.execute(
                "SELECT COALESCE(COUNT(*), 0) + 1 FROM pack_files WHERE object_type=? AND zoom_group=?",
                (object_type, zoom_group),
            ).fetchone()[0]
        )
        pack_dir = self._pack_dir(object_type, zoom_group)
        pack_dir.mkdir(parents=True, exist_ok=True)
        pack_name = self._pack_file_name(object_type, zoom_group, next_index)
        relative_path = str((pack_dir / pack_name).relative_to(self.pack_root))
        conn.execute(
            """
            INSERT INTO pack_files(
                object_type, zoom_group, pack_name, relative_path, soft_limit_bytes, used_bytes, object_count, status
            ) VALUES (?, ?, ?, ?, ?, 0, 0, 'active')
            """,
            (object_type, zoom_group, pack_name, relative_path, self.soft_limit_bytes),
        )
        return conn.execute("SELECT * FROM pack_files WHERE pack_id=last_insert_rowid()").fetchone()

    def store_bytes_batch(self, conn: sqlite3.Connection, *, items: list[PackWriteRequest]) -> list[StoredObject]:
        if not items:
            return []
        requests: list[tuple[PackWriteRequest, str]] = []
        object_ids: list[str] = []
        for item in items:
            object_id = hashlib.sha256(item.payload).hexdigest()
            requests.append((item, object_id))
            object_ids.append(object_id)

        existing_map: dict[str, StoredObject] = {}
        chunk_size = 500
        for offset_idx in range(0, len(object_ids), chunk_size):
            chunk = object_ids[offset_idx : offset_idx + chunk_size]
            placeholders = ",".join("?" for _ in chunk)
            rows = conn.execute(
                f"SELECT object_id, pack_id, offset, length, sha256 FROM object_entries WHERE object_id IN ({placeholders})",
                tuple(chunk),
            ).fetchall()
            for row in rows:
                existing_map[str(row["object_id"])] = StoredObject(
                    object_id=str(row["object_id"]),
                    pack_id=int(row["pack_id"]),
                    offset=int(row["offset"]),
                    length=int(row["length"]),
                    sha256=str(row["sha256"]),
                )

        pending_unique: list[tuple[PackWriteRequest, str]] = []
        seen_pending: set[str] = set()
        for item, object_id in requests:
            if object_id in existing_map or object_id in seen_pending:
                continue
            pending_unique.append((item, object_id))
            seen_pending.add(object_id)

        grouped: dict[tuple[str, str], list[tuple[PackWriteRequest, str]]] = {}
        for item, object_id in pending_unique:
            grouped.setdefault((item.object_type, item.zoom_group), []).append((item, object_id))

        inserted_rows: list[tuple[str, str, str, str, str, str, int, int, int, str, int]] = []
        pack_updates: dict[int, tuple[int, int]] = {}
        for (object_type, zoom_group), group_items in grouped.items():
            current_pack = None
            current_pack_id = 0
            current_pack_path: Path | None = None
            current_used = 0
            fh = None
            try:
                for item, object_id in group_items:
                    if current_pack is None or current_used + len(item.payload) > int(current_pack["soft_limit_bytes"]):
                        if fh is not None:
                            fh.close()
                        current_pack = self._ensure_active_pack(conn, object_type, zoom_group, len(item.payload))
                        current_pack_id = int(current_pack["pack_id"])
                        current_pack_path = self.pack_root / str(current_pack["relative_path"])
                        current_pack_path.parent.mkdir(parents=True, exist_ok=True)
                        current_used = int(current_pack["used_bytes"])
                        fh = current_pack_path.open("ab")
                    assert fh is not None
                    offset = int(fh.tell())
                    fh.write(item.payload)
                    length = len(item.payload)
                    current_used += length
                    inserted_rows.append(
                        (
                            object_id,
                            object_type,
                            zoom_group,
                            item.payload_encoding,
                            item.payload_codec,
                            item.source_url,
                            item.source_kind,
                            current_pack_id,
                            offset,
                            length,
                            object_id,
                            length,
                        )
                    )
                    prev_bytes, prev_count = pack_updates.get(current_pack_id, (0, 0))
                    pack_updates[current_pack_id] = (prev_bytes + length, prev_count + 1)
            finally:
                if fh is not None:
                    fh.close()

        if inserted_rows:
            conn.executemany(
                """
                INSERT INTO object_entries(
                    object_id, object_type, zoom_group, payload_encoding, payload_codec,
                    source_url, source_kind, pack_id, offset, length, sha256, size_bytes
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                inserted_rows,
            )
            conn.executemany(
                """
                UPDATE pack_files
                SET used_bytes = used_bytes + ?,
                    object_count = object_count + ?,
                    updated_at = CURRENT_TIMESTAMP
                WHERE pack_id=?
                """,
                [(used_bytes, object_count, pack_id) for pack_id, (used_bytes, object_count) in pack_updates.items()],
            )
            inserted_ids = [row[0] for row in inserted_rows]
            for offset_idx in range(0, len(inserted_ids), chunk_size):
                chunk = inserted_ids[offset_idx : offset_idx + chunk_size]
                placeholders = ",".join("?" for _ in chunk)
                rows = conn.execute(
                    f"SELECT object_id, pack_id, offset, length, sha256 FROM object_entries WHERE object_id IN ({placeholders})",
                    tuple(chunk),
                ).fetchall()
                for row in rows:
                    existing_map[str(row["object_id"])] = StoredObject(
                        object_id=str(row["object_id"]),
                        pack_id=int(row["pack_id"]),
                        offset=int(row["offset"]),
                        length=int(row["length"]),
                        sha256=str(row["sha256"]),
                    )

        return [existing_map[object_id] for _item, object_id in requests]

    def read_bytes(self, conn: sqlite3.Connection, object_id: str) -> bytes:
        row = conn.execute(
            """
            SELECT o.offset, o.length, p.relative_path
            FROM object_entries o
            JOIN pack_files p ON p.pack_id = o.pack_id
            WHERE o.object_id=?
            """,
            (object_id,),
        ).fetchone()
        if row is None:
            raise KeyError(object_id)
        pack_path = self.pack_root / Path(str(row["relative_path"]).replace("\\", "/"))
        with pack_path.open("rb") as fh:
            fh.seek(int(row["offset"]))
            return fh.read(int(row["length"]))
