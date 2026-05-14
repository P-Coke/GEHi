from __future__ import annotations

import json
from pathlib import Path
import time

from .catalog import catalog_session, initialize_catalog
from .config import AppConfig
from .pack_store import PackStore, PackWriteRequest
from .workspace import Workspace


TILE_SIZE = 256


def _settle_processed_manifest(manifest_path: Path, processed_records: int) -> bool:
    if processed_records <= 0:
        return False
    tmp_path = manifest_path.with_suffix(manifest_path.suffix + ".tmp")
    skipped = 0
    remaining = 0
    with manifest_path.open("r", encoding="utf-8") as src, tmp_path.open("w", encoding="utf-8") as dst:
        for line in src:
            if line.strip() and skipped < processed_records:
                skipped += 1
                continue
            if line.strip():
                remaining += 1
            dst.write(line)
    if remaining > 0:
        for attempt in range(5):
            try:
                tmp_path.replace(manifest_path)
                break
            except PermissionError:
                if attempt >= 4:
                    raise
                time.sleep(0.2 * (attempt + 1))
        return False
    tmp_path.unlink(missing_ok=True)
    archived_path = manifest_path.with_suffix(manifest_path.suffix + ".archived")
    for attempt in range(5):
        try:
            manifest_path.rename(archived_path)
            break
        except PermissionError:
            if attempt >= 4:
                raise
            time.sleep(0.2 * (attempt + 1))
    return True


def _archive_manifest_batch(
    workspace: Workspace,
    config: AppConfig,
    *,
    manifest_paths: list[Path],
    record_limit: int,
) -> tuple[int, int]:
    records: list[dict] = []
    manifest_record_counts: dict[Path, int] = {}
    manifest_segment_paths: dict[Path, set[Path]] = {}
    for manifest_path in manifest_paths:
        count = 0
        segment_paths: set[Path] = set()
        with manifest_path.open("r", encoding="utf-8") as fh:
            for line in fh:
                line = line.strip()
                if not line:
                    continue
                if len(records) >= record_limit:
                    break
                record = json.loads(line)
                records.append(record)
                count += 1
                segment_paths.add(Path(str(record["segment_path"])))
        manifest_record_counts[manifest_path] = count
        manifest_segment_paths[manifest_path] = segment_paths
        if len(records) >= record_limit:
            break
    if not records:
        for manifest_path in manifest_paths:
            if manifest_path.exists() and manifest_path.stat().st_size == 0:
                manifest_path.rename(manifest_path.with_suffix(manifest_path.suffix + ".empty"))
        return 0, 0

    payloads_by_key: dict[tuple[str, int, int], bytes] = {}
    records_by_segment: dict[Path, list[dict]] = {}
    for record in records:
        records_by_segment.setdefault(Path(str(record["segment_path"])), []).append(record)
    for segment_path, segment_records in records_by_segment.items():
        with segment_path.open("rb") as fh:
            for record in segment_records:
                offset = int(record["offset"])
                length = int(record["length"])
                key = (str(segment_path), offset, length)
                if key in payloads_by_key:
                    continue
                fh.seek(offset)
                payloads_by_key[key] = fh.read(length)

    requests: list[PackWriteRequest] = []
    dedupe_index: dict[tuple[int, str], int] = {}
    record_to_request_index: list[int] = []
    for record in records:
        dedupe_key = (int(record["zoom"]), str(record["source_url"]))
        existing_idx = dedupe_index.get(dedupe_key)
        if existing_idx is not None:
            record_to_request_index.append(existing_idx)
            continue
        payload = payloads_by_key[(str(record["segment_path"]), int(record["offset"]), int(record["length"]))]
        dedupe_index[dedupe_key] = len(requests)
        record_to_request_index.append(len(requests))
        requests.append(
            PackWriteRequest(
                object_type="tile",
                zoom_group=f"z{int(record['zoom'])}",
                payload=payload,
                payload_encoding="decoded",
                payload_codec="jpeg",
                source_url=str(record["source_url"]),
                source_kind="landing_segment",
            )
        )

    initialize_catalog(workspace.paths.catalog_db_path)
    pack_store = PackStore(pack_root=workspace.paths.packs_dir, soft_limit_mb=config.storage.pack_soft_limit_mb)
    with catalog_session(workspace.paths.catalog_db_path) as conn:
        stored_batch = pack_store.store_bytes_batch(conn, items=requests)
        tile_entry_rows: list[tuple[int, str, str, str, int, int, str]] = []
        sample_hit_rows: list[tuple[str, int, str, str, str]] = []
        tile_entry_seen: set[tuple[int, str, str, str]] = set()
        sample_hit_seen: set[tuple[str, int, str, str, str]] = set()
        for record, request_idx in zip(records, record_to_request_index, strict=False):
            stored = stored_batch[request_idx]
            zoom = int(record["zoom"])
            tile_path = str(record["tile_path"])
            actual_date = str(record["actual_date"])
            object_id = stored.object_id
            source_url = str(record["source_url"])
            tile_entry_key = (zoom, tile_path, actual_date, object_id)
            if tile_entry_key not in tile_entry_seen:
                tile_entry_seen.add(tile_entry_key)
                tile_entry_rows.append((zoom, tile_path, actual_date, object_id, TILE_SIZE, TILE_SIZE, source_url))
            sample_hit_key = (str(record["sample_id"]), zoom, tile_path, actual_date, object_id)
            if sample_hit_key not in sample_hit_seen:
                sample_hit_seen.add(sample_hit_key)
                sample_hit_rows.append(sample_hit_key)
        conn.executemany(
            """
            INSERT OR IGNORE INTO tile_entries(
                zoom, tile_path, actual_date, provider_name, object_id, image_format,
                pixel_width, pixel_height, source_url
            ) VALUES (?, ?, ?, 'google_earth', ?, 'jpeg', ?, ?, ?)
            """,
            tile_entry_rows,
        )
        conn.executemany(
            """
            INSERT OR IGNORE INTO tile_sample_hits(sample_id, zoom, tile_path, actual_date, object_id)
            VALUES (?, ?, ?, ?, ?)
            """,
            sample_hit_rows,
        )

    consumed_segment_paths: set[Path] = set()
    for manifest_path, processed_records in manifest_record_counts.items():
        if processed_records <= 0:
            continue
        if _settle_processed_manifest(manifest_path, processed_records):
            consumed_segment_paths.update(manifest_segment_paths.get(manifest_path, set()))
    for segment_path in consumed_segment_paths:
        segment_path.unlink(missing_ok=True)
    return len(records), len(records)


def run_archive(config: AppConfig, workspace: Workspace, *, zoom: int, batch_id: int, batch_limit: int | None = None, record_limit: int | None = None) -> dict[str, int]:
    workspace.ensure_layout()
    batch_limit = int(batch_limit or config.archive.batch_size)
    record_limit = int(record_limit or config.archive.record_limit)
    batch_dir = workspace.landing_batch_dir(zoom, batch_id)
    batch_dir.mkdir(parents=True, exist_ok=True)
    archived_objects = 0
    archived_hits = 0
    workspace.mark_batch_state(zoom, batch_id, phase="archiving")
    while True:
        manifests = sorted(batch_dir.glob("*.jsonl"))
        if not manifests:
            break
        count, hits = _archive_manifest_batch(workspace, config, manifest_paths=manifests[: max(1, batch_limit)], record_limit=max(1, record_limit))
        if count == 0 and hits == 0:
            break
        archived_objects += count
        archived_hits += hits
        workspace.append_batch_event(zoom, batch_id, "archive_batch_committed", {"objects_archived": count, "hits_archived": hits})
    workspace.mark_batch_state(zoom, batch_id, phase="archived", archived_objects=archived_objects, archived_hits=archived_hits)
    return {"objects_archived": archived_objects, "hits_archived": archived_hits}
