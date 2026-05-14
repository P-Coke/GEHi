from __future__ import annotations

import importlib.util
import json
import shutil
import tempfile
import unittest
from pathlib import Path

from gehi.cli import build_parser
from gehi.config import load_config
from gehi.workspace import Workspace


ROOT = Path(__file__).resolve().parents[1]
CONFIG_PATH = ROOT / "config" / "gehi.example.toml"


class GehiReleaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tempdir = tempfile.mkdtemp(prefix="gehi_release_")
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

    def _archive_one_tile(self) -> None:
        from gehi.archive import run_archive
        from gehi.download.segment import LocalLandingSegmentWriter
        from gehi.tasks import build_tasks

        self._write_sample()
        scan_dir = self._write_scan_run()
        result = build_tasks(self.workspace, zoom=18, scan_run=str(scan_dir), min_points_hit=1)
        batch_id = int(result["batch_id"])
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
        run_archive(self.config, self.workspace, zoom=18, batch_id=batch_id)

    def test_config_paths_are_relative_to_config_file(self) -> None:
        config = load_config(CONFIG_PATH)
        self.assertTrue(config.workspace_root.is_absolute())
        self.assertTrue(str(config.workspace_root).endswith("workspace"))
        self.assertIsNone(config.proto_source_dir)

    def test_cli_contains_release_commands(self) -> None:
        parser = build_parser()
        help_text = parser.format_help()
        self.assertIn("export", help_text)
        self.assertIn("doctor", help_text)
        self.assertIn("retry-failed", help_text)

    def test_source_tree_has_no_clean_pipeline_imports(self) -> None:
        for path in (ROOT / "src" / "gehi").rglob("*.py"):
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("clean_pipeline", text, str(path))

    def test_descriptor_assets_exist(self) -> None:
        assets_dir = ROOT / "src" / "gehi" / "assets"
        self.assertTrue((assets_dir / "DbrootV2.desc").exists())
        self.assertTrue((assets_dir / "Quadtreeset.desc").exists())
        self.assertFalse((assets_dir / "DbrootV2.cs").exists())
        self.assertFalse((assets_dir / "Quadtreeset.cs").exists())

    @unittest.skipUnless(
        importlib.util.find_spec("rasterio") is not None and importlib.util.find_spec("google.protobuf") is not None,
        "export dependencies are required",
    )
    def test_export_formats(self) -> None:
        from gehi.export import export_geopackages, export_geotiffs, export_jpegs

        self._archive_one_tile()
        gpkg_exports = export_geopackages(self.config, self.workspace, zooms=[18], sample_ids=["plot_1"], replace=True)
        tif_exports = export_geotiffs(self.config, self.workspace, zooms=[18], sample_ids=["plot_1"], replace=True)
        jpg_exports = export_jpegs(self.config, self.workspace, zooms=[18], sample_ids=["plot_1"], replace=True)
        self.assertEqual(len(gpkg_exports), 1)
        self.assertEqual(len(tif_exports), 1)
        self.assertEqual(len(jpg_exports), 1)
        self.assertTrue(gpkg_exports[0][2].exists())
        self.assertTrue(tif_exports[0][2].exists())
        self.assertTrue(jpg_exports[0][2].exists())


if __name__ == "__main__":
    unittest.main()
