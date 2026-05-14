from __future__ import annotations

import json
from pathlib import Path

from .jsonio import append_jsonl, count_jsonl, iter_jsonl, read_jsonl, stable_hash_bucket, utc_now_text, write_json
from .workspace import Workspace


def _latest_or_explicit_scan_run(workspace: Workspace, scan_run: str | None) -> Path:
    if scan_run:
        path = Path(scan_run)
        if path.is_dir():
            return path
        candidate = workspace.paths.scan_runs_dir / scan_run
        if candidate.is_dir():
            return candidate
        raise FileNotFoundError(scan_run)
    latest = workspace.latest_scan_run()
    if latest is None:
        raise RuntimeError("no scan runs found")
    return latest


def build_tasks(
    workspace: Workspace,
    *,
    zoom: int,
    scan_run: str | None,
    min_points_hit: int,
    batch_id: int | None = None,
    retry_of: int | None = None,
) -> dict[str, int | str]:
    workspace.ensure_layout()
    scan_run_dir = _latest_or_explicit_scan_run(workspace, scan_run)
    samples = workspace.sample_map()
    rows = read_jsonl(scan_run_dir / "scan_candidates.jsonl")
    tasks: list[dict] = []
    for row in rows:
        if int(row["zoom"]) != int(zoom):
            continue
        if int(row["points_hit"]) < int(min_points_hit):
            continue
        sample_id = str(row["sample_id"])
        sample = samples.get(sample_id)
        if sample is None:
            continue
        bbox = sample["bbox"]
        tasks.append(
            {
                "task_id": f"{sample_id}|{row['imagery_date']}|z{int(zoom)}",
                "sample_id": sample_id,
                "imagery_date": str(row["imagery_date"]),
                "target_zoom": int(zoom),
                "max_observed_zoom": int(row.get("max_observed_zoom", zoom)),
                "provider_name": "google_earth",
                "bbox": bbox,
            }
        )
    if not tasks:
        raise RuntimeError(f"no task candidates for z{zoom}")
    resolved_batch_id = int(batch_id or workspace.next_batch_id(zoom))
    workspace.ensure_batch_dirs(zoom, resolved_batch_id)
    tasks_path = workspace.batch_tasks_path(zoom, resolved_batch_id)
    with tasks_path.open("w", encoding="utf-8") as fh:
        for task in tasks:
            fh.write(json.dumps(task, ensure_ascii=False) + "\n")
    batch_payload = {
        "batch_id": resolved_batch_id,
        "target_zoom": int(zoom),
        "scan_run_dir": str(scan_run_dir),
        "created_at": utc_now_text(),
        "retry_of": retry_of,
        "task_count": len(tasks),
        "sample_count": len({task["sample_id"] for task in tasks}),
    }
    write_json(workspace.batch_file(zoom, resolved_batch_id, "batch.json"), batch_payload)
    write_json(
        workspace.batch_file(zoom, resolved_batch_id, "state.json"),
        {
            "phase": "tasks_built",
            "tasks_total": len(tasks),
            "done_tasks": 0,
            "failed_tasks": 0,
            "pending_tasks": len(tasks),
            "updated_at": utc_now_text(),
        },
    )
    append_jsonl(
        workspace.batch_file(zoom, resolved_batch_id, "events.jsonl"),
        {"timestamp": utc_now_text(), "event_type": "tasks_built", "payload": {"task_count": len(tasks), "scan_run_dir": str(scan_run_dir)}},
    )
    return {"batch_id": resolved_batch_id, "tasks_built": len(tasks), "scan_run_dir": str(scan_run_dir)}


def split_batch(
    workspace: Workspace,
    *,
    zoom: int,
    batch_id: int,
    workers: int,
    bucket_mode: str,
) -> dict[str, int]:
    workers = max(1, int(workers))
    tasks = read_jsonl(workspace.batch_tasks_path(zoom, batch_id))
    assignments_dir = workspace.batch_assignments_dir(zoom, batch_id)
    assignments_dir.mkdir(parents=True, exist_ok=True)
    buckets: list[list[dict]] = [[] for _ in range(workers)]
    for task in tasks:
        key = str(task["sample_id"]) if bucket_mode == "sample" else str(task["task_id"])
        buckets[stable_hash_bucket(key, workers)].append(task)
    for worker_id, rows in enumerate(buckets):
        path = assignments_dir / f"worker_{worker_id:02d}.jsonl"
        with path.open("w", encoding="utf-8") as fh:
            for row in rows:
                fh.write(json.dumps(row, ensure_ascii=False) + "\n")
    batch = dict(workspace.load_batch_json(zoom, batch_id, "batch.json", {}) or {})
    batch["worker_count"] = workers
    batch["bucket_mode"] = bucket_mode
    batch["updated_at"] = utc_now_text()
    write_json(workspace.batch_file(zoom, batch_id, "batch.json"), batch)
    workspace.append_batch_event(zoom, batch_id, "tasks_split", {"workers": workers, "bucket_mode": bucket_mode})
    workspace.mark_batch_state(zoom, batch_id, phase="tasks_split", pending_tasks=len(tasks))
    return {"workers": workers, "tasks_total": len(tasks)}


def retry_failed_batch(workspace: Workspace, *, zoom: int, batch_id: int) -> dict[str, int]:
    failed_rows: list[dict] = []
    for path in sorted(workspace.batch_failed_dir(zoom, batch_id).glob("worker_*.failed.jsonl")):
        failed_rows.extend(read_jsonl(path))
    if not failed_rows:
        raise RuntimeError("no failed tasks found")
    task_map = {str(row["task_id"]): row for row in read_jsonl(workspace.batch_tasks_path(zoom, batch_id))}
    retry_tasks = [task_map[str(row["task_id"])] for row in failed_rows if str(row["task_id"]) in task_map]
    if not retry_tasks:
        raise RuntimeError("failed task ids do not map to tasks.jsonl")
    new_batch_id = workspace.next_batch_id(zoom)
    workspace.ensure_batch_dirs(zoom, new_batch_id)
    tasks_path = workspace.batch_tasks_path(zoom, new_batch_id)
    with tasks_path.open("w", encoding="utf-8") as fh:
        for task in retry_tasks:
            fh.write(json.dumps(task, ensure_ascii=False) + "\n")
    old_batch = dict(workspace.load_batch_json(zoom, batch_id, "batch.json", {}) or {})
    write_json(
        workspace.batch_file(zoom, new_batch_id, "batch.json"),
        {
            "batch_id": new_batch_id,
            "target_zoom": int(zoom),
            "created_at": utc_now_text(),
            "retry_of": batch_id,
            "task_count": len(retry_tasks),
            "sample_count": len({task["sample_id"] for task in retry_tasks}),
            "scan_run_dir": old_batch.get("scan_run_dir", ""),
        },
    )
    write_json(
        workspace.batch_file(zoom, new_batch_id, "state.json"),
        {
            "phase": "tasks_built",
            "tasks_total": len(retry_tasks),
            "done_tasks": 0,
            "failed_tasks": 0,
            "pending_tasks": len(retry_tasks),
            "updated_at": utc_now_text(),
        },
    )
    workspace.append_batch_event(zoom, new_batch_id, "retry_batch_created", {"source_batch_id": batch_id, "task_count": len(retry_tasks)})
    return {"batch_id": new_batch_id, "retry_tasks": len(retry_tasks)}


def batch_task_count(workspace: Workspace, *, zoom: int, batch_id: int) -> int:
    return count_jsonl(workspace.batch_tasks_path(zoom, batch_id))


def done_task_ids(workspace: Workspace, *, zoom: int, batch_id: int) -> set[str]:
    found: set[str] = set()
    for path in workspace.batch_done_dir(zoom, batch_id).glob("worker_*.done.jsonl"):
        for row in iter_jsonl(path):
            found.add(str(row["task_id"]))
    return found


def failed_task_ids(workspace: Workspace, *, zoom: int, batch_id: int) -> set[str]:
    found: set[str] = set()
    for path in workspace.batch_failed_dir(zoom, batch_id).glob("worker_*.failed.jsonl"):
        for row in iter_jsonl(path):
            found.add(str(row["task_id"]))
    return found
