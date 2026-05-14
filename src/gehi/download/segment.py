from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import threading
import time


@dataclass(frozen=True)
class LocalLandingResult:
    queue_id: int
    dedupe_key: str
    payload_path: Path
    created_new: bool


@dataclass
class _OpenSegment:
    segment_fh: object
    manifest_fh: object
    segment_path: Path
    manifest_path: Path
    record_count: int = 0
    used_bytes: int = 0


class LocalLandingSegmentWriter:
    def __init__(
        self,
        *,
        root: Path,
        zoom: int,
        batch_id: int,
        worker_label: str,
        max_records_per_segment: int,
        max_bytes_per_segment_mb: int,
        flush_interval: int,
    ) -> None:
        self.root = root
        self.zoom = int(zoom)
        self.batch_id = int(batch_id)
        self.worker_label = worker_label
        self._lock = threading.Lock()
        self._counter = 0
        self._segment_counter = 0
        self._flush_interval = max(1, int(flush_interval))
        self._max_records_per_segment = max(1, int(max_records_per_segment))
        self._max_bytes_per_segment = max(1, int(max_bytes_per_segment_mb)) * 1024 * 1024
        self._handle: _OpenSegment | None = None
        self.base_dir = self.root / f"z{self.zoom}" / f"batch_{self.batch_id:04d}"
        self.base_dir.mkdir(parents=True, exist_ok=True)

    def _close_handle(self, handle: _OpenSegment) -> None:
        try:
            handle.segment_fh.flush()
            handle.manifest_fh.flush()
        finally:
            try:
                handle.segment_fh.close()
            finally:
                handle.manifest_fh.close()

    def _open_handle(self, payload_length: int) -> _OpenSegment:
        existing = self._handle
        if (
            existing is not None
            and existing.record_count < self._max_records_per_segment
            and existing.used_bytes + payload_length <= self._max_bytes_per_segment
        ):
            return existing
        if existing is not None:
            self._close_handle(existing)
        self._segment_counter += 1
        stem = f"{self.worker_label}_{os.getpid()}_{int(time.time())}_{self._segment_counter:04d}"
        segment_path = self.base_dir / f"{stem}.segment"
        manifest_path = self.base_dir / f"{stem}.jsonl"
        handle = _OpenSegment(
            segment_fh=segment_path.open("ab", buffering=1024 * 1024),
            manifest_fh=manifest_path.open("a", encoding="utf-8", buffering=1024 * 1024),
            segment_path=segment_path,
            manifest_path=manifest_path,
        )
        self._handle = handle
        return handle

    def store_tile(
        self,
        *,
        sample_id: str,
        imagery_date: str,
        zoom: int,
        tile_path: str,
        actual_date: str,
        source_url: str,
        payload: bytes,
    ) -> LocalLandingResult:
        sha256 = hashlib.sha256(payload).hexdigest()
        with self._lock:
            handle = self._open_handle(len(payload))
            handle.segment_fh.seek(0, os.SEEK_END)
            offset = int(handle.segment_fh.tell())
            handle.segment_fh.write(payload)
            handle.record_count += 1
            handle.used_bytes += len(payload)
            self._counter += 1
            record = {
                "batch_id": self.batch_id,
                "sample_id": sample_id,
                "imagery_date": imagery_date,
                "zoom": int(zoom),
                "tile_path": tile_path,
                "actual_date": actual_date,
                "source_url": source_url,
                "sha256": sha256,
                "segment_path": str(handle.segment_path),
                "offset": offset,
                "length": len(payload),
                "created_at": time.strftime("%Y-%m-%d %H:%M:%S"),
            }
            handle.manifest_fh.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")
            if handle.record_count % self._flush_interval == 0:
                handle.segment_fh.flush()
                handle.manifest_fh.flush()
        return LocalLandingResult(queue_id=self._counter, dedupe_key=source_url, payload_path=handle.segment_path, created_new=True)

    def close(self) -> None:
        with self._lock:
            if self._handle is not None:
                self._close_handle(self._handle)
                self._handle = None
