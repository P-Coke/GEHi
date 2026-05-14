from __future__ import annotations

import json
import shutil
import sqlite3
import tempfile
import unittest
from pathlib import Path

from gehi.archive import run_archive
from gehi.config import load_config
from gehi.download.segment import LocalLandingSegmentWriter
from gehi.tasks import build_tasks, split_batch
from gehi.workspace import Workspace


ROOT = Path(__file__).resolve().parents[1]
CONFIG_PATH = ROOT / "config" / "gehi.example.toml"


class GehiFileBackendTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tempdir = tempfile.mkdtemp(prefix="gehi_test_")
        self.workspace_root = Path(self.tempdir) / "workspace"
        self.workspace = Workspace(self.workspace_root)
        self.workspace.ensure_layout()
        self.config = load_config(CONFIG_PATH, workspace_override=self.workspace_root)

    def tearDown(self) -> None:
        shutil.rmtree(self.tempdir, ignore_errors=True)

    def _write_sample(self) -> None:
        with self.workspace.samples_path.open("w", encoding="utf-8") as fh:
            fh.write(
                json.dumps(
                    {
                        "sample_id": "plot_1",
                        "source_name": "test",
                        "source_file": "test.shp",
                        "group_name": "manual",
                        "dominant_shrub": "shrub",
                        "placemark_name": "plot_1",
                        "bbox": {"min_lat": 0.0, "min_lon": 0.0, "max_lat": 0.001, "max_lon": 0.001},
                        "geometry_wkt": "POLYGON((0 0,0 0.001,0.001 0.001,0.001 0,0 0))",
                        "points": [[0.0, 0.0], [0.0, 0.001], [0.001, 0.001], [0.001, 0.0]],
                        "properties": {},
                    },
                    ensure_ascii=False,
                )
                + "\n"
            )

    def _write_scan_run(self) -> Path:
        scan_dir = self.workspace.paths.scan_runs_dir / "scan_smoke"
        scan_dir.mkdir(parents=True, exist_ok=True)
        with (scan_dir / "scan_candidates.jsonl").open("w", encoding="utf-8") as fh:
            fh.write(
                json.dumps(
                    {
                        "sample_id": "plot_1",
                        "group_name": "manual",
                        "imagery_date": "2020/01/01",
                        "zoom": 18,
                        "points_hit": 1,
                        "point_total": 1,
                        "max_observed_zoom": 18,
                    },
                    ensure_ascii=False,
                )
                + "\n"
            )
        return scan_dir

    def test_build_and_split_batch(self) -> None:
        self._write_sample()
        scan_dir = self._write_scan_run()
        result = build_tasks(self.workspace, zoom=18, scan_run=str(scan_dir), min_points_hit=1)
        batch_id = int(result["batch_id"])
        split = split_batch(self.workspace, zoom=18, batch_id=batch_id, workers=2, bucket_mode="sample")
        self.assertEqual(split["workers"], 2)
        self.assertTrue(self.workspace.batch_tasks_path(18, batch_id).exists())
        self.assertTrue((self.workspace.batch_assignments_dir(18, batch_id) / "worker_00.jsonl").exists())

    def test_archive_segment_manifest(self) -> None:
        self._write_sample()
        scan_dir = self._write_scan_run()
        result = build_tasks(self.workspace, zoom=18, scan_run=str(scan_dir), min_points_hit=1)
        batch_id = int(result["batch_id"])
        split_batch(self.workspace, zoom=18, batch_id=batch_id, workers=1, bucket_mode="sample")
        writer = LocalLandingSegmentWriter(
            root=self.workspace.paths.landing_segments_dir,
            zoom=18,
            batch_id=batch_id,
            worker_label="worker_00",
            max_records_per_segment=20000,
            max_bytes_per_segment_mb=512,
            flush_interval=1,
        )
        payload = b"\xff\xd8\xff\xe0JFIF\x00" + b"0" * 128 + b"\xff\xd9"
        writer.store_tile(
            sample_id="plot_1",
            imagery_date="2020/01/01",
            zoom=18,
            tile_path="0123012301230123012",
            actual_date="2020/01/01",
            source_url="https://example.invalid/tile",
            payload=payload,
        )
        writer.close()
        archive = run_archive(self.config, self.workspace, zoom=18, batch_id=batch_id)
        self.assertEqual(archive["objects_archived"], 1)
        with sqlite3.connect(self.workspace.paths.catalog_db_path) as conn:
            self.assertEqual(conn.execute("SELECT COUNT(*) FROM tile_entries").fetchone()[0], 1)
            self.assertEqual(conn.execute("SELECT COUNT(*) FROM tile_sample_hits").fetchone()[0], 1)


if __name__ == "__main__":
    unittest.main()
