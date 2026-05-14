from __future__ import annotations

from datetime import datetime, timedelta
import json
from pathlib import Path
import sqlite3

from .catalog import initialize_catalog, initialize_metadata
from .config import AppConfig
from .jsonio import load_json, read_jsonl, utc_now_text
from .tasks import done_task_ids, failed_task_ids, retry_failed_batch, split_batch
from .workspace import Workspace


def resolve_batch(workspace: Workspace, *, zoom: int | None = None, batch_id: int | None = None) -> tuple[int, int]:
    if batch_id is not None:
        if zoom is not None:
            return int(zoom), int(batch_id)
        for batch_dir in workspace.list_batches():
            if batch_dir.name == f"batch_{int(batch_id):04d}":
                resolved_zoom = int(batch_dir.parent.name[1:])
                return resolved_zoom, int(batch_id)
        raise RuntimeError(f"batch not found: {batch_id}")
    batch_dir = workspace.latest_batch(zoom=zoom)
    if batch_dir is None:
        raise RuntimeError("no batch found")
    return int(batch_dir.parent.name[1:]), int(batch_dir.name.split("_", 1)[1])


def status_summary(workspace: Workspace, *, zoom: int | None = None, batch_id: int | None = None, recent_minutes: int = 10) -> dict:
    zoom, batch_id = resolve_batch(workspace, zoom=zoom, batch_id=batch_id)
    batch = dict(workspace.load_batch_json(zoom, batch_id, "batch.json", {}) or {})
    state = dict(workspace.load_batch_json(zoom, batch_id, "state.json", {}) or {})
    tasks_total = len(read_jsonl(workspace.batch_tasks_path(zoom, batch_id)))
    done_total = len(done_task_ids(workspace, zoom=zoom, batch_id=batch_id))
    failed_total = len(failed_task_ids(workspace, zoom=zoom, batch_id=batch_id))
    pending_total = max(0, tasks_total - done_total - failed_total)
    progress_rows = []
    for path in sorted(workspace.batch_progress_dir(zoom, batch_id).glob("worker_*.progress.json")):
        payload = dict(load_json(path, {}) or {})
        payload["worker_file"] = path.name
        progress_rows.append(payload)
    segment_dir = workspace.landing_batch_dir(zoom, batch_id)
    segment_bytes = sum(path.stat().st_size for path in segment_dir.glob("*.segment") if path.is_file()) if segment_dir.exists() else 0
    manifest_count = len(list(segment_dir.glob("*.jsonl"))) if segment_dir.exists() else 0
    archived_count = len(list(segment_dir.glob("*.archived"))) if segment_dir.exists() else 0
    events = workspace.load_events(zoom, batch_id)
    cutoff = datetime.now().astimezone() - timedelta(minutes=recent_minutes)
    bytes_recent = 0
    tiles_recent = 0
    for event in events:
        try:
            created_at = datetime.fromisoformat(str(event["timestamp"]))
        except Exception:
            continue
        if created_at < cutoff:
            continue
        payload = event.get("payload", {})
        if event.get("event_type") == "task_completed":
            bytes_recent += int(payload.get("downloaded_bytes", 0))
            tiles_recent += int(payload.get("downloaded_tiles", 0))
    rate_mbps = bytes_recent / max(recent_minutes * 60, 1) / 1024 / 1024
    safe_to_archive = pending_total == 0 and manifest_count > 0
    return {
        "zoom": zoom,
        "batch_id": batch_id,
        "phase": state.get("phase", batch.get("phase", "unknown")),
        "tasks_total": tasks_total,
        "done_tasks": done_total,
        "failed_tasks": failed_total,
        "pending_tasks": pending_total,
        "workers": progress_rows,
        "recent_download_mbps": round(rate_mbps, 3),
        "recent_download_tiles": tiles_recent,
        "segment_bytes": segment_bytes,
        "segment_manifest_count": manifest_count,
        "segment_archived_count": archived_count,
        "safe_to_archive": safe_to_archive,
        "updated_at": state.get("updated_at", batch.get("updated_at", "")),
    }


def doctor_summary(config: AppConfig, workspace: Workspace, *, zoom: int | None = None, batch_id: int | None = None) -> dict:
    workspace.ensure_layout()
    issues: list[str] = []
    warnings: list[str] = []
    for name, slot in config.proxies.items():
        if not slot.proxy_url:
            warnings.append(f"proxy slot {name} is running in direct mode")
        if not slot.controller:
            warnings.append(f"proxy slot {name} missing controller")
        if not slot.secret:
            warnings.append(f"proxy slot {name} missing secret")
    try:
        initialize_catalog(workspace.paths.catalog_db_path)
        with sqlite3.connect(workspace.paths.catalog_db_path) as conn:
            conn.execute("SELECT name FROM sqlite_master LIMIT 1").fetchone()
    except Exception as exc:  # noqa: BLE001
        issues.append(f"catalog sqlite unreadable: {exc}")
    try:
        initialize_metadata(workspace.paths.metadata_db_path)
        with sqlite3.connect(workspace.paths.metadata_db_path) as conn:
            conn.execute("SELECT name FROM sqlite_master LIMIT 1").fetchone()
    except Exception as exc:  # noqa: BLE001
        issues.append(f"metadata sqlite unreadable: {exc}")
    if workspace.list_batches():
        zoom, batch_id = resolve_batch(workspace, zoom=zoom, batch_id=batch_id)
        summary = status_summary(workspace, zoom=zoom, batch_id=batch_id)
        if summary["pending_tasks"] == 0 and summary["segment_manifest_count"] == 0 and summary["phase"] != "archived":
            warnings.append("batch has no pending tasks and no live manifests; archive may already be complete")
        done_ids = done_task_ids(workspace, zoom=zoom, batch_id=batch_id)
        failed_ids = failed_task_ids(workspace, zoom=zoom, batch_id=batch_id)
        duplicates = done_ids & failed_ids
        if duplicates:
            issues.append(f"task ids present in both done and failed: {len(duplicates)}")
        for path in workspace.landing_batch_dir(zoom, batch_id).glob("*.jsonl"):
            with path.open("r", encoding="utf-8") as fh:
                for line_no, line in enumerate(fh, start=1):
                    line = line.strip()
                    if not line:
                        continue
                    record = json.loads(line)
                    segment_path = Path(str(record["segment_path"]))
                    if not segment_path.exists():
                        issues.append(f"missing segment file for manifest {path.name}:{line_no}")
                        break
                    if int(record["offset"]) + int(record["length"]) > segment_path.stat().st_size:
                        issues.append(f"segment bounds invalid for manifest {path.name}:{line_no}")
                        break
    return {"issues": issues, "warnings": warnings, "checked_at": utc_now_text()}


def cleanup_workspace(workspace: Workspace, *, execute: bool) -> dict:
    candidates: list[Path] = []
    for path in workspace.paths.landing_segments_dir.rglob("*.archived"):
        candidates.append(path)
    for path in workspace.paths.landing_segments_dir.rglob("*.empty"):
        candidates.append(path)
    for name in ("sample_geopackages_probe", "sample_geopackages_smoke"):
        probe = workspace.paths.output_dir / name
        if probe.exists():
            candidates.append(probe)
    return workspace.quarantine_paths(candidates, execute=execute)


def resume_batch(config: AppConfig, workspace: Workspace, *, zoom: int | None = None, batch_id: int | None = None, workers: int = 2, bucket_mode: str = "sample", export_after: bool = False) -> dict:
    from .archive import run_archive
    from .download.worker import run_download_batch
    from .export import export_geopackages

    zoom, batch_id = resolve_batch(workspace, zoom=zoom, batch_id=batch_id)
    batch = dict(workspace.load_batch_json(zoom, batch_id, "batch.json", {}) or {})
    worker_count = int(batch.get("worker_count", workers))
    split_mode = str(batch.get("bucket_mode", bucket_mode))
    if not list(workspace.batch_assignments_dir(zoom, batch_id).glob("worker_*.jsonl")):
        split_batch(workspace, zoom=zoom, batch_id=batch_id, workers=worker_count, bucket_mode=split_mode)
    download_summary = run_download_batch(config, workspace, zoom=zoom, batch_id=batch_id, workers=worker_count, bucket_mode=split_mode)
    archive_summary = run_archive(config, workspace, zoom=zoom, batch_id=batch_id)
    result = {"zoom": zoom, "batch_id": batch_id, "download": download_summary, "archive": archive_summary}
    if export_after:
        sample_ids = sorted({str(row["sample_id"]) for row in read_jsonl(workspace.batch_tasks_path(zoom, batch_id))})
        exports = export_geopackages(config, workspace, zooms=[zoom], sample_ids=sample_ids)
        result["exported_samples"] = len(exports)
    return result


def create_retry_batch(workspace: Workspace, *, zoom: int | None = None, batch_id: int | None = None) -> dict:
    zoom, batch_id = resolve_batch(workspace, zoom=zoom, batch_id=batch_id)
    return retry_failed_batch(workspace, zoom=zoom, batch_id=batch_id)
