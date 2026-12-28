"""Automated contract & offline unit tests for the GEHi AI Agent Skill."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import io
import json
import os
import re
import tarfile
import tempfile
import threading
import unittest
import zipfile
from pathlib import Path

import gehi

REPO_ROOT = Path(__file__).resolve().parents[2]
SKILL_DIR = REPO_ROOT / "skills" / "gehi"
SCRIPTS_DIR = SKILL_DIR / "scripts"
ASSETS_DIR = SKILL_DIR / "assets"


def _load_script_module(script_name: str):
    path = SCRIPTS_DIR / script_name
    spec = importlib.util.spec_from_file_location(path.stem, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _parse_frontmatter(md_text: str) -> tuple[dict[str, str], str]:
    normalized = md_text.replace("\r\n", "\n")
    if not normalized.startswith("---\n"):
        raise AssertionError("SKILL.md must begin with YAML frontmatter '---'")
    end = normalized.find("\n---\n", 4)
    if end == -1:
        raise AssertionError("SKILL.md frontmatter closing '---' not found")
    fm_block = normalized[4:end]
    body = normalized[end + 5 :]

    fields: dict[str, str] = {}
    current_key: str | None = None
    buf: list[str] = []

    def _flush() -> None:
        if current_key is not None:
            fields[current_key] = " ".join(s.strip() for s in buf if s.strip())

    for line in fm_block.splitlines():
        if line.startswith("  ") and current_key is not None:
            buf.append(line.strip())
            continue
        if ":" in line:
            _flush()
            k, v = line.split(":", 1)
            current_key = k.strip()
            v = v.strip()
            buf = [] if v in {">-", "|", ">", "|-", ""} else [v]
    _flush()
    return fields, body


class TestSkillProgressiveContract(unittest.TestCase):
    def test_skill_md_frontmatter_size_budget_and_links(self) -> None:
        skill_md = SKILL_DIR / "SKILL.md"
        raw_bytes = skill_md.read_bytes()
        text = raw_bytes.decode("utf-8")
        lines = text.splitlines()

        # Hard progressive-disclosure context budget
        self.assertLessEqual(
            len(raw_bytes),
            2200,
            f"SKILL.md is {len(raw_bytes)} bytes (> 2200 byte budget); offload details to references/",
        )
        self.assertLessEqual(
            len(lines),
            70,
            f"SKILL.md is {len(lines)} lines (> 70 line budget); keep entry router lean",
        )

        fm, body = _parse_frontmatter(text)
        self.assertEqual(fm.get("name"), SKILL_DIR.name)
        desc = fm.get("description", "")
        self.assertTrue(desc, "frontmatter description must be non-empty")
        self.assertLessEqual(len(desc), 1024)
        self.assertIn("Do NOT use", desc, "description should contain explicit negative triggers")
        self.assertEqual(fm.get("license"), "MIT")
        self.assertIn("compatibility", fm)
        self.assertIn("metadata", fm)

        # Every referenced local path in SKILL.md must exist on disk
        rel_refs = set(
            re.findall(r"(?:references|scripts|assets)/[A-Za-z0-9._/-]+", text)
        )
        self.assertGreaterEqual(len(rel_refs), 5)
        for rel in rel_refs:
            target = SKILL_DIR / rel.rstrip("/")
            self.assertTrue(
                target.exists(),
                f"SKILL.md references missing path: {rel} ({target})",
            )
        self.assertIn("ensure_gehi.py", body)

    def test_claude_plugin_manifests_valid_and_point_to_skills(self) -> None:
        plugin_dir = REPO_ROOT / ".claude-plugin"
        mp = json.loads((plugin_dir / "marketplace.json").read_text(encoding="utf-8"))
        pl = json.loads((plugin_dir / "plugin.json").read_text(encoding="utf-8"))

        self.assertEqual(mp["name"], "gehi")
        self.assertEqual(pl["name"], "gehi")
        self.assertEqual(pl["version"], gehi.__version__)
        self.assertGreaterEqual(len(mp["plugins"]), 1)

        skills_rel = pl["skills"]
        self.assertTrue((REPO_ROOT / skills_rel).is_dir())
        for skill_entry in mp["plugins"][0]["skills"]:
            skill_path = REPO_ROOT / skill_entry
            self.assertTrue((skill_path / "SKILL.md").is_file(), f"Missing SKILL.md at {skill_path}")

    def test_workspace_version_consistency_across_all_manifests(self) -> None:
        cargo_text = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
        cargo_m = re.search(
            r"(?ms)^\[workspace\.package\].*?^version\s*=\s*\"([^\"]+)\"",
            cargo_text,
        )
        self.assertIsNotNone(cargo_m, "Missing [workspace.package] version in Cargo.toml")
        assert cargo_m is not None
        cargo_ver = cargo_m.group(1)

        pyproj_text = (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
        pyproj_m = re.search(
            r"(?ms)^\[project\].*?^version\s*=\s*\"([^\"]+)\"",
            pyproj_text,
        )
        self.assertIsNotNone(pyproj_m, "Missing [project] version in pyproject.toml")
        assert pyproj_m is not None
        pyproj_ver = pyproj_m.group(1)

        plugin_dir = REPO_ROOT / ".claude-plugin"
        pl = json.loads((plugin_dir / "plugin.json").read_text(encoding="utf-8"))
        mp = json.loads((plugin_dir / "marketplace.json").read_text(encoding="utf-8"))

        self.assertEqual(cargo_ver, pyproj_ver, "Cargo.toml and pyproject.toml versions diverged")
        self.assertEqual(cargo_ver, pl["version"], "Cargo.toml and plugin.json versions diverged")
        self.assertEqual(
            cargo_ver,
            mp["metadata"]["version"],
            "Cargo.toml and marketplace.json metadata.version diverged",
        )
        self.assertEqual(
            cargo_ver,
            mp["plugins"][0]["version"],
            "Cargo.toml and marketplace.json plugins[0].version diverged",
        )

        qgis_meta = (REPO_ROOT / "qgis" / "gehi_qgis" / "metadata.txt").read_text(encoding="utf-8")
        qgis_m = re.search(r"(?m)^version\s*=\s*([^\r\n]+)$", qgis_meta)
        self.assertIsNotNone(qgis_m, "Missing version in qgis/gehi_qgis/metadata.txt")
        assert qgis_m is not None
        self.assertEqual(
            cargo_ver,
            qgis_m.group(1).strip(),
            "Cargo.toml and qgis/gehi_qgis/metadata.txt versions diverged",
        )

    def test_assets_templates_match_real_gehi_schemas(self) -> None:
        # 1. SelectionRule JSON templates
        yearly = json.loads((ASSETS_DIR / "rules_yearly.json").read_text(encoding="utf-8"))
        self.assertIsInstance(yearly, list)
        self.assertEqual(yearly[0]["rule"]["kind"], "yearly")
        self.assertNotIn("preferred_sources", yearly[0]["rule"])

        latest_n = json.loads((ASSETS_DIR / "rules_latest_n.json").read_text(encoding="utf-8"))
        self.assertIsInstance(latest_n, list)
        self.assertEqual(latest_n[0]["rule"]["kind"], "latest_n")
        self.assertGreaterEqual(latest_n[0]["rule"]["n"], 1)

        # 2. JSONL mixed dual-source tasks template
        task_lines = [
            ln.strip()
            for ln in (ASSETS_DIR / "tasks.jsonl").read_text(encoding="utf-8").splitlines()
            if ln.strip()
        ]
        self.assertGreaterEqual(len(task_lines), 2)
        sources_seen = set()
        for ln in task_lines:
            obj = json.loads(ln)
            self.assertIn("zoom", obj)
            self.assertIn("output", obj)
            sources_seen.add(obj.get("source"))
        self.assertEqual(sources_seen, {"google", "wayback"})

        # 3. proxies.toml accepted directly by real gehi.Client(proxy_file=...)
        with tempfile.TemporaryDirectory() as tmp:
            with gehi.Client(
                cache_dir=Path(tmp) / "cache",
                proxy_file=ASSETS_DIR / "proxies.toml",
                disable_system_proxy=True,
            ) as client:
                self.assertIn("egresses=2", repr(client))

    def test_evals_json_structure_and_references(self) -> None:
        evals_path = SKILL_DIR / "evals" / "evals.json"
        doc = json.loads(evals_path.read_text(encoding="utf-8"))
        self.assertEqual(doc["skill"], "gehi")
        cases = doc["cases"]
        pos = [c for c in cases if c.get("should_trigger") is True]
        neg = [c for c in cases if c.get("should_trigger") is False]
        self.assertGreaterEqual(len(pos), 6)
        self.assertGreaterEqual(len(neg), 4)
        for c in pos:
            for ref in c.get("expected_files", []):
                self.assertTrue((SKILL_DIR / ref).exists(), f"Eval {c['id']} references missing {ref}")

    def test_references_stay_aligned_with_server_and_interactive_python_apis(self) -> None:
        recipes = (SKILL_DIR / "references" / "recipes.md").read_text(encoding="utf-8")
        for token in ("gehi serve", "WMTSCapabilities.xml", "/api/point-dates", "metadataLayerUrl"):
            self.assertIn(token, recipes, f"recipes.md missing expected server/Wayback token: {token}")

        py_api = (SKILL_DIR / "references" / "python-api.md").read_text(encoding="utf-8")
        for token in ("identify_point", "inspect_viewport", "render_point_patch", "tile_size=256"):
            self.assertIn(token, py_api, f"python-api.md missing expected SDK token: {token}")


class TestEnsureGehiScript(unittest.TestCase):
    def test_inspect_mode_returns_valid_json(self) -> None:
        mod = _load_script_module("ensure_gehi.py")
        buf = io.StringIO()
        import contextlib

        with contextlib.redirect_stdout(buf):
            rc = mod.main([])
        self.assertEqual(rc, 0)
        data = json.loads(buf.getvalue())
        self.assertTrue(data["ok"])
        self.assertIn("cli", data)
        self.assertIn("python_sdk", data)
        self.assertTrue(data["python_sdk"]["installed"])
        self.assertEqual(data["python_sdk"]["version"], gehi.__version__)

    def test_install_cli_mock_release_verifies_sha256_and_rejects_tampering(self) -> None:
        mod = _load_script_module("ensure_gehi.py")
        plat = mod.detect_platform()
        asset_name = plat["release_asset"]
        bin_name = plat["binary_name"]
        assert asset_name and bin_name

        # Build a valid mock archive matching current platform
        fake_binary = b"#!/bin/sh\necho 'gehi 1.1.0-mock'\n" if os.name != "nt" else b"MZ-FAKE-GEHI-BINARY"
        archive_buf = io.BytesIO()
        if asset_name.endswith(".zip"):
            with zipfile.ZipFile(archive_buf, "w") as zf:
                zf.writestr(bin_name, fake_binary)
        else:
            with tarfile.open(fileobj=archive_buf, mode="w:gz") as tf:
                ti = tarfile.TarInfo(name=bin_name)
                ti.size = len(fake_binary)
                tf.addfile(ti, io.BytesIO(fake_binary))
        archive_bytes = archive_buf.getvalue()
        good_sha = hashlib.sha256(archive_bytes).hexdigest()

        routes: dict[str, bytes] = {
            f"/{asset_name}": archive_bytes,
            "/SHA256SUMS.txt": f"{good_sha}  {asset_name}\n".encode(),
        }

        class _Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                body = routes.get(self.path)
                if body is None:
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                return

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        host, port = srv.server_address
        base_url = f"http://{host}:{port}"
        thread = threading.Thread(target=srv.serve_forever, daemon=True)
        thread.start()

        try:
            with tempfile.TemporaryDirectory() as tmp:
                bin_dir = Path(tmp) / "bin"
                res = mod.install_cli(
                    version="v1.1.0",
                    release_base_url=base_url,
                    bin_dir=str(bin_dir),
                    update_path=False,
                )
                self.assertTrue(res["sha256_verified"])
                self.assertEqual(res["sha256"], good_sha)
                installed = Path(res["cli_path"])
                self.assertTrue(installed.is_file())
                self.assertEqual(installed.read_bytes(), fake_binary)

                # Tamper checksum -> must fail and NOT write destination file
                routes["/SHA256SUMS.txt"] = f"{'0' * 64}  {asset_name}\n".encode()
                bad_dir = Path(tmp) / "bad_bin"
                with self.assertRaises(RuntimeError) as ctx:
                    mod.install_cli(
                        version="v1.1.0",
                        release_base_url=base_url,
                        bin_dir=str(bad_dir),
                        update_path=False,
                    )
                self.assertIn("SHA-256 mismatch", str(ctx.exception))
                self.assertFalse((bad_dir / bin_name).exists())
        finally:
            srv.shutdown()
            srv.server_close()
            thread.join(timeout=5)

    def test_extract_single_binary_rejects_path_traversal(self) -> None:
        mod = _load_script_module("ensure_gehi.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            evil_zip = tmp_path / "evil.zip"
            with zipfile.ZipFile(evil_zip, "w") as zf:
                zf.writestr("../escape/gehi.exe", b"evil")
            with self.assertRaises(ValueError):
                mod.extract_single_binary(evil_zip, "gehi.exe", tmp_path / "out" / "gehi.exe")

    def test_find_cli_honors_gehi_bin_env(self) -> None:
        mod = _load_script_module("ensure_gehi.py")
        with tempfile.TemporaryDirectory() as tmp:
            fake_cli = Path(tmp) / "gehi-custom"
            fake_cli.write_bytes(b"stub")
            old = os.environ.get("GEHI_BIN")
            os.environ["GEHI_BIN"] = str(fake_cli)
            try:
                res = mod.find_cli("windows", "gehi.exe")
                self.assertTrue(res["installed"])
                self.assertEqual(Path(res["path"]).resolve(), fake_cli.resolve())
            finally:
                if old is None:
                    os.environ.pop("GEHI_BIN", None)
                else:
                    os.environ["GEHI_BIN"] = old


class TestSummarizeCatalogScript(unittest.TestCase):
    def test_summarize_dates_json_catalog_csv_and_matrix_csv(self) -> None:
        mod = _load_script_module("summarize_catalog.py")

        # 1. Dates JSON envelope
        dates_env = json.dumps(
            {
                "ok": True,
                "schema_version": "1",
                "command": "dates",
                "data": {
                    "source": "all",
                    "zoom": 17,
                    "records": [
                        {"source": "google", "date": "2024-06-01", "coverage_ratio": 0.95, "tile_count": 12},
                        {"source": "wayback", "date": "2022-08-01", "coverage_ratio": 1.0, "tile_count": 12},
                        {"source": "google", "date": "2018-01-01", "coverage_ratio": 0.2, "tile_count": 2},
                    ],
                },
            }
        )
        s_dates = mod.summarize_text(dates_env, min_coverage=0.8, max_rows=10)
        self.assertEqual(s_dates["kind"], "dates_json")
        self.assertEqual(s_dates["total_matched"], 2)
        md_dates = mod.render_markdown(s_dates)
        self.assertIn("2024-06-01", md_dates)
        self.assertNotIn("2018-01-01", md_dates)

        # 2. catalog.csv
        cat_csv = (
            "feature_id,source,date,year,month,provider_id,provider_name,coverage_ratio,exact_tiles,total_tiles,zoom,select\n"
            "plot_1,google_earth,2024-06-01,2024,6,1,Maxar,0.98,10,10,17,1\n"
            "plot_1,esri_wayback,2022-08-01,2022,8,0,Esri,1.0,10,10,17,0\n"
            "plot_2,google_earth,2020-05-01,2020,5,1,Maxar,0.40,4,10,17,0\n"
        )
        s_cat = mod.summarize_text(cat_csv, min_coverage=0.8, max_rows=10)
        self.assertEqual(s_cat["kind"], "catalog_csv")
        self.assertEqual(s_cat["feature_count"], 1)
        self.assertEqual(s_cat["selected_rows"], 1)
        md_cat = mod.render_markdown(s_cat)
        self.assertIn("plot_1", md_cat)
        self.assertNotIn("plot_2", md_cat)

        # 3. coverage_matrix.csv
        mat_csv = "feature_id,2020,2022,2024\nplot_1,2020-05-01 (95%),,2024-06-01 (100%)\nplot_2,,2022-08-01 (90%),\n"
        s_mat = mod.summarize_text(mat_csv, max_rows=10)
        self.assertEqual(s_mat["kind"], "coverage_matrix_csv")
        self.assertEqual(s_mat["per_year_hits"], {"2020": 1, "2022": 1, "2024": 1})
        md_mat = mod.render_markdown(s_mat)
        self.assertIn("2/3", md_mat)

        # 4. gehi-server GET /api/dates `timeline` JSON format
        srv_timeline = json.dumps(
            {
                "ok": True,
                "source": "all",
                "zoom": 16,
                "timeline": [
                    {"source": "google", "date": "2024-09-10", "coverage_ratio": 0.92, "tile_count": 12},
                    {"source": "wayback", "date": "2024-02-15", "coverage_ratio": 0.85, "tile_count": 10, "release_num": 64776},
                    {"source": "wayback", "date": "2020-01-01", "coverage_ratio": 0.25, "tile_count": 3, "release_num": 10001},
                ],
            }
        )
        s_srv = mod.summarize_text(srv_timeline, min_coverage=0.8, max_rows=10)
        self.assertEqual(s_srv["kind"], "dates_json")
        self.assertEqual(s_srv["total_matched"], 2)
        self.assertEqual(s_srv["rows"][0]["date"], "2024-09-10")
        self.assertEqual(s_srv["rows"][1]["release_num"], 64776)
        md_srv = mod.render_markdown(s_srv)
        self.assertIn("wayback (r64776)", md_srv)

        # 5. gehi dates --point --source wayback (empty dates: [], populated releases: [...])
        wb_point = json.dumps(
            {
                "ok": True,
                "command": "dates",
                "data": {
                    "source": "wayback",
                    "zoom": 17,
                    "all_dates": ["2024-02-15", "2022-06-01"],
                    "dates": [],
                    "releases": [
                        {"release_num": 64776, "release_date": "2024-02-15"},
                        {"release_num": 45134, "release_date": "2022-06-01"},
                    ],
                },
            }
        )
        s_wb = mod.summarize_text(wb_point, max_rows=10)
        self.assertEqual(s_wb["kind"], "dates_json")
        self.assertEqual(s_wb["total_matched"], 2)
        self.assertEqual(s_wb["rows"][0]["release_num"], 64776)


if __name__ == "__main__":
    unittest.main()
