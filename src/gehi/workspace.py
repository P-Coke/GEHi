from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import Iterable

from .jsonio import append_jsonl, load_json, read_jsonl, utc_now_text, write_json


@dataclass(frozen=True)
class WorkspacePaths:
    root: Path
    samples_dir: Path
    scan_runs_dir: Path
    task_batches_dir: Path
    landing_segments_dir: Path
    packs_dir: Path
    catalog_dir: Path
    output_dir: Path
    logs_dir: Path
    catalog_db_path: Path
    metadata_db_path: Path
    cleanup_quarantine_dir: Path


class Workspace:
    def __init__(self, root: Path) -> None:
        root = root.resolve()
        self.paths = WorkspacePaths(
            root=root,
            samples_dir=root / "samples",
            scan_runs_dir=root / "scan_runs",
            task_batches_dir=root / "task_batches",
            landing_segments_dir=root / "landing_segments",
            packs_dir=root / "packs",
            catalog_dir=root / "catalog",
            output_dir=root / "output",
            logs_dir=root / "logs",
            catalog_db_path=root / "catalog" / "catalog.sqlite",
            metadata_db_path=root / "catalog" / "metadata.sqlite",
            cleanup_quarantine_dir=root / "_cleanup_quarantine",
        )

    def ensure_layout(self) -> None:
        for path in (
            self.paths.root,
            self.paths.samples_dir,
            self.paths.scan_runs_dir,
            self.paths.task_batches_dir,
            self.paths.landing_segments_dir,
            self.paths.packs_dir,
            self.paths.catalog_dir,
            self.paths.output_dir,
            self.paths.logs_dir,
        ):
            path.mkdir(parents=True, exist_ok=True)

    @property
    def samples_path(self) -> Path:
        return self.paths.samples_dir / "samples.jsonl"

    def list_scan_runs(self) -> list[Path]:
        if not self.paths.scan_runs_dir.exists():
            return []
        return sorted([path for path in self.paths.scan_runs_dir.iterdir() if path.is_dir()])

    def latest_scan_run(self) -> Path | None:
        runs = self.list_scan_runs()
        return runs[-1] if runs else None

    def zoom_batches_dir(self, zoom: int) -> Path:
        return self.paths.task_batches_dir / f"z{int(zoom)}"

    def list_batches(self, zoom: int | None = None) -> list[Path]:
        roots: list[Path]
        if zoom is None:
            roots = [path for path in self.paths.task_batches_dir.glob("z*") if path.is_dir()]
        else:
            roots = [self.zoom_batches_dir(zoom)]
        batches: list[Path] = []
        for root in roots:
            if root.exists():
                batches.extend(sorted([path for path in root.glob("batch_*") if path.is_dir()]))
        return sorted(batches)

    def latest_batch(self, zoom: int | None = None) -> Path | None:
        batches = self.list_batches(zoom=zoom)
        return batches[-1] if batches else None

    def next_batch_id(self, zoom: int) -> int:
        existing: list[int] = []
        for batch_dir in self.zoom_batches_dir(zoom).glob("batch_*"):
            try:
                existing.append(int(batch_dir.name.split("_", 1)[1]))
            except Exception:
                continue
        return max(existing, default=0) + 1

    def batch_dir(self, zoom: int, batch_id: int) -> Path:
        return self.zoom_batches_dir(zoom) / f"batch_{int(batch_id):04d}"

    def landing_batch_dir(self, zoom: int, batch_id: int) -> Path:
        return self.paths.landing_segments_dir / f"z{int(zoom)}" / f"batch_{int(batch_id):04d}"

    def batch_file(self, zoom: int, batch_id: int, name: str) -> Path:
        return self.batch_dir(zoom, batch_id) / name

    def load_batch_json(self, zoom: int, batch_id: int, name: str, default: object | None = None):
        return load_json(self.batch_file(zoom, batch_id, name), default)

    def write_batch_json(self, zoom: int, batch_id: int, name: str, payload: object) -> None:
        write_json(self.batch_file(zoom, batch_id, name), payload)

    def append_batch_event(self, zoom: int, batch_id: int, event_type: str, payload: dict | None = None) -> None:
        append_jsonl(
            self.batch_file(zoom, batch_id, "events.jsonl"),
            {
                "timestamp": utc_now_text(),
                "event_type": event_type,
                "payload": payload or {},
            },
        )

    def batch_tasks_path(self, zoom: int, batch_id: int) -> Path:
        return self.batch_file(zoom, batch_id, "tasks.jsonl")

    def batch_assignments_dir(self, zoom: int, batch_id: int) -> Path:
        return self.batch_dir(zoom, batch_id) / "assignments"

    def batch_progress_dir(self, zoom: int, batch_id: int) -> Path:
        return self.batch_dir(zoom, batch_id) / "progress"

    def batch_done_dir(self, zoom: int, batch_id: int) -> Path:
        return self.batch_dir(zoom, batch_id) / "done"

    def batch_failed_dir(self, zoom: int, batch_id: int) -> Path:
        return self.batch_dir(zoom, batch_id) / "failed"

    def ensure_batch_dirs(self, zoom: int, batch_id: int) -> None:
        for path in (
            self.batch_dir(zoom, batch_id),
            self.batch_assignments_dir(zoom, batch_id),
            self.batch_progress_dir(zoom, batch_id),
            self.batch_done_dir(zoom, batch_id),
            self.batch_failed_dir(zoom, batch_id),
            self.landing_batch_dir(zoom, batch_id),
        ):
            path.mkdir(parents=True, exist_ok=True)

    def sample_rows(self) -> list[dict]:
        return read_jsonl(self.samples_path)

    def sample_map(self) -> dict[str, dict]:
        return {str(row["sample_id"]): row for row in self.sample_rows()}

    def mark_batch_state(self, zoom: int, batch_id: int, **updates) -> dict:
        state = dict(self.load_batch_json(zoom, batch_id, "state.json", {}) or {})
        state.update(updates)
        state["updated_at"] = utc_now_text()
        self.write_batch_json(zoom, batch_id, "state.json", state)
        return state

    def load_events(self, zoom: int, batch_id: int) -> list[dict]:
        return read_jsonl(self.batch_file(zoom, batch_id, "events.jsonl"))

    def quarantine_paths(self, items: Iterable[Path], *, execute: bool) -> dict:
        stamp = utc_now_text().replace(":", "").replace("+", "_").replace("-", "")
        root = self.paths.cleanup_quarantine_dir / stamp
        moved: list[dict] = []
        for item in items:
            if not item.exists():
                continue
            rel = item.resolve().relative_to(self.paths.root)
            target = root / rel
            moved.append({"source": str(item), "target": str(target)})
            if execute:
                target.parent.mkdir(parents=True, exist_ok=True)
                item.rename(target)
        return {"quarantine_root": str(root), "items": moved}
