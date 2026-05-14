from __future__ import annotations

import concurrent.futures
from pathlib import Path
import threading

from ..config import AppConfig
from ..jsonio import append_jsonl, load_json, read_jsonl, utc_now_text, write_json
from ..tasks import done_task_ids, failed_task_ids, split_batch
from ..workspace import Workspace
from .providers.google_earth import GoogleEarthProvider


_EVENT_LOCK = threading.Lock()


def _append_batch_event(workspace: Workspace, zoom: int, batch_id: int, event_type: str, payload: dict) -> None:
    with _EVENT_LOCK:
        workspace.append_batch_event(zoom, batch_id, event_type, payload)


def _worker_assignment_path(workspace: Workspace, *, zoom: int, batch_id: int, worker_id: int) -> Path:
    return workspace.batch_assignments_dir(zoom, batch_id) / f"worker_{worker_id:02d}.jsonl"


def _worker_progress_path(workspace: Workspace, *, zoom: int, batch_id: int, worker_id: int) -> Path:
    return workspace.batch_progress_dir(zoom, batch_id) / f"worker_{worker_id:02d}.progress.json"


def _worker_done_path(workspace: Workspace, *, zoom: int, batch_id: int, worker_id: int) -> Path:
    return workspace.batch_done_dir(zoom, batch_id) / f"worker_{worker_id:02d}.done.jsonl"


def _worker_failed_path(workspace: Workspace, *, zoom: int, batch_id: int, worker_id: int) -> Path:
    return workspace.batch_failed_dir(zoom, batch_id) / f"worker_{worker_id:02d}.failed.jsonl"


def _run_single_worker(config: AppConfig, workspace: Workspace, *, zoom: int, batch_id: int, worker_id: int, proxy_slot_name: str) -> dict[str, int]:
    assignment_path = _worker_assignment_path(workspace, zoom=zoom, batch_id=batch_id, worker_id=worker_id)
    tasks = read_jsonl(assignment_path)
    progress_path = _worker_progress_path(workspace, zoom=zoom, batch_id=batch_id, worker_id=worker_id)
    done_path = _worker_done_path(workspace, zoom=zoom, batch_id=batch_id, worker_id=worker_id)
    failed_path = _worker_failed_path(workspace, zoom=zoom, batch_id=batch_id, worker_id=worker_id)
    progress = dict(load_json(progress_path, {}) or {})
    processed_ids = {str(row["task_id"]) for row in read_jsonl(done_path)} | {str(row["task_id"]) for row in read_jsonl(failed_path)}
    provider = GoogleEarthProvider(
        config,
        workspace,
        proxy_slot_name=proxy_slot_name,
        zoom=zoom,
        batch_id=batch_id,
        worker_label=f"worker_{worker_id:02d}",
    )
    done_count = int(progress.get("done_count", 0))
    failed_count = int(progress.get("failed_count", 0))
    downloaded_tiles = int(progress.get("downloaded_tiles", 0))
    downloaded_bytes = int(progress.get("downloaded_bytes", 0))
    try:
        for index, task in enumerate(tasks):
            task_id = str(task["task_id"])
            if task_id in processed_ids:
                continue
            write_json(
                progress_path,
                {
                    "worker_id": worker_id,
                    "proxy_slot": proxy_slot_name,
                    "offset": index,
                    "task_total": len(tasks),
                    "active_task_id": task_id,
                    "done_count": done_count,
                    "failed_count": failed_count,
                    "downloaded_tiles": downloaded_tiles,
                    "downloaded_bytes": downloaded_bytes,
                    "state": "running",
                    "updated_at": utc_now_text(),
                },
            )
            try:
                result = provider.fetch_task(task)
                success = int(result.stored_hits) > 0 or int(result.downloaded_tiles) > 0
            except Exception as exc:  # noqa: BLE001
                result = None
                success = False
                error_text = str(exc)
            else:
                error_text = ""
            record = {
                "timestamp": utc_now_text(),
                "task_id": task_id,
                "sample_id": task["sample_id"],
                "imagery_date": task["imagery_date"],
                "target_zoom": task["target_zoom"],
                "worker_id": worker_id,
                "proxy_slot": proxy_slot_name,
            }
            if success and result is not None:
                record.update(
                    {
                        "downloaded_tiles": int(result.downloaded_tiles),
                        "stored_hits": int(result.stored_hits),
                        "exact_hits": int(result.exact_hits),
                        "failed_tiles": int(result.failed_tiles),
                        "downloaded_bytes": int(result.downloaded_bytes),
                    }
                )
                append_jsonl(done_path, record)
                done_count += 1
                downloaded_tiles += int(result.downloaded_tiles)
                downloaded_bytes += int(result.downloaded_bytes)
                _append_batch_event(
                    workspace,
                    zoom,
                    batch_id,
                    "task_completed",
                    {
                        "task_id": task_id,
                        "worker_id": worker_id,
                        "downloaded_tiles": int(result.downloaded_tiles),
                        "downloaded_bytes": int(result.downloaded_bytes),
                        "proxy_slot": proxy_slot_name,
                    },
                )
            else:
                record["error"] = error_text or "no_usable_tiles"
                append_jsonl(failed_path, record)
                failed_count += 1
                _append_batch_event(
                    workspace,
                    zoom,
                    batch_id,
                    "task_failed",
                    {
                        "task_id": task_id,
                        "worker_id": worker_id,
                        "error": record["error"],
                        "proxy_slot": proxy_slot_name,
                    },
                )
            write_json(
                progress_path,
                {
                    "worker_id": worker_id,
                    "proxy_slot": proxy_slot_name,
                    "offset": index + 1,
                    "task_total": len(tasks),
                    "active_task_id": "",
                    "done_count": done_count,
                    "failed_count": failed_count,
                    "downloaded_tiles": downloaded_tiles,
                    "downloaded_bytes": downloaded_bytes,
                    "state": "running",
                    "updated_at": utc_now_text(),
                },
            )
    finally:
        provider.close()
    write_json(
        progress_path,
        {
            "worker_id": worker_id,
            "proxy_slot": proxy_slot_name,
            "offset": len(tasks),
            "task_total": len(tasks),
            "active_task_id": "",
            "done_count": done_count,
            "failed_count": failed_count,
            "downloaded_tiles": downloaded_tiles,
            "downloaded_bytes": downloaded_bytes,
            "state": "completed",
            "updated_at": utc_now_text(),
        },
    )
    return {"done_count": done_count, "failed_count": failed_count, "downloaded_tiles": downloaded_tiles, "downloaded_bytes": downloaded_bytes}


def run_download_batch(
    config: AppConfig,
    workspace: Workspace,
    *,
    zoom: int,
    batch_id: int,
    workers: int,
    bucket_mode: str,
    proxy_slots: list[str] | None = None,
) -> dict[str, int]:
    workspace.ensure_layout()
    batch = dict(workspace.load_batch_json(zoom, batch_id, "batch.json", {}) or {})
    if not workspace.batch_assignments_dir(zoom, batch_id).exists() or not list(workspace.batch_assignments_dir(zoom, batch_id).glob("worker_*.jsonl")):
        split_batch(workspace, zoom=zoom, batch_id=batch_id, workers=workers, bucket_mode=bucket_mode)
    assignment_paths = sorted(workspace.batch_assignments_dir(zoom, batch_id).glob("worker_*.jsonl"))
    proxy_order = list(proxy_slots or config.download_google_earth.slot_order or ("primary",))
    workspace.mark_batch_state(zoom, batch_id, phase="downloading")
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(assignment_paths))) as executor:
        futures = []
        for worker_id, _path in enumerate(assignment_paths):
            futures.append(
                executor.submit(
                    _run_single_worker,
                    config,
                    workspace,
                    zoom=zoom,
                    batch_id=batch_id,
                    worker_id=worker_id,
                    proxy_slot_name=proxy_order[worker_id % len(proxy_order)],
                )
            )
        for future in concurrent.futures.as_completed(futures):
            future.result()
    done_total = len(done_task_ids(workspace, zoom=zoom, batch_id=batch_id))
    failed_total = len(failed_task_ids(workspace, zoom=zoom, batch_id=batch_id))
    total = len(read_jsonl(workspace.batch_tasks_path(zoom, batch_id)))
    pending_total = max(0, total - done_total - failed_total)
    workspace.mark_batch_state(
        zoom,
        batch_id,
        phase="downloaded" if pending_total == 0 else "download_incomplete",
        tasks_total=total,
        done_tasks=done_total,
        failed_tasks=failed_total,
        pending_tasks=pending_total,
    )
    workspace.append_batch_event(zoom, batch_id, "download_completed", {"tasks_total": total, "done_tasks": done_total, "failed_tasks": failed_total})
    batch["worker_count"] = len(assignment_paths)
    batch["bucket_mode"] = batch.get("bucket_mode", bucket_mode)
    batch["updated_at"] = utc_now_text()
    write_json(workspace.batch_file(zoom, batch_id, "batch.json"), batch)
    return {"tasks_total": total, "done_tasks": done_total, "failed_tasks": failed_total, "pending_tasks": pending_total}
