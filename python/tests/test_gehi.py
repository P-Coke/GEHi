"""Comprehensive test suite for the `gehi` Python abi3-py39 wheel bindings."""

from __future__ import annotations

import csv
import datetime
import http.server
import io
import json
import re
import sqlite3
import struct
import tempfile
import threading
import unittest
import zipfile
import zlib
from pathlib import Path

import numpy as np
from PIL import Image

import gehi

# ---------------------------------------------------------------------------
# Minimal Keyhole Proto2 + Zlib + XOR + JPEG Synthetic Fixture Helpers
# ---------------------------------------------------------------------------


def _encode_varint(val: int) -> bytes:
    out = bytearray()
    while True:
        b = val & 0x7F
        val >>= 7
        if val:
            b |= 0x80
        out.append(b)
        if not val:
            break
    return bytes(out)


def _varint_field(field_num: int, val: int) -> bytes:
    return _encode_varint(field_num << 3) + _encode_varint(val)


def _bytes_field(field_num: int, data: bytes) -> bytes:
    return _encode_varint((field_num << 3) | 2) + _encode_varint(len(data)) + data


def _group_field(field_num: int, inner: bytes) -> bytes:
    return (
        _encode_varint((field_num << 3) | 3)
        + inner
        + _encode_varint((field_num << 3) | 4)
    )


def _pack_zlib(plain: bytes) -> bytes:
    return struct.pack("<II", 0x7468DEAD, len(plain)) + zlib.compress(plain)


def _keyhole_xor(key: bytes, data: bytes) -> bytes:
    out = bytearray(data)
    off = 16
    klen = len(key)
    for i in range(len(out)):
        out[i] ^= key[off]
        off += 1
        if (off & 7) == 0:
            off += 16
        if off >= klen:
            off = (off + 8) % 24
    return bytes(out)


def _pack_date(year: int, month: int, day: int) -> int:
    return (year << 9) | (month << 5) | day


def _make_solid_jpeg(rgb: tuple[int, int, int]) -> bytes:
    img = Image.new("RGB", (256, 256), color=rgb)
    buf = io.BytesIO()
    img.save(buf, format="JPEG", quality=95)
    return buf.getvalue()


def _build_mock_dbroot(
    key: bytes, quadtree_version: int, providers: dict[int, str]
) -> bytes:
    ver_proto = _varint_field(1, quadtree_version)
    root_proto = bytearray(_bytes_field(13, ver_proto))
    for pid, text in providers.items():
        copy_proto = _bytes_field(2, text.encode("utf-8"))
        prov_proto = _varint_field(1, pid) + _bytes_field(2, copy_proto)
        root_proto += _bytes_field(3, prov_proto)

    packed = _pack_zlib(bytes(root_proto))
    encrypted = _keyhole_xor(key, packed)
    return _bytes_field(2, key) + _bytes_field(3, encrypted)


def _build_mock_packet(
    key: bytes,
    packet_epoch: int,
    nodes: list[dict],
) -> bytes:
    pkt = bytearray(_varint_field(1, packet_epoch))
    for node in nodes:
        tile = gehi.tile_from_path(node["path"])
        subindex = tile["subindex"]

        node_proto = bytearray()
        if node.get("cache_node_epoch", 0) > 0:
            node_proto += _varint_field(2, node["cache_node_epoch"])
        if node.get("default_imagery_epoch", 0) > 0:
            layer0 = _varint_field(1, 0) + _varint_field(
                2, node["default_imagery_epoch"]
            )
            node_proto += _bytes_field(3, layer0)
        dated = node.get("dated", [])
        if dated:
            dates_layer = bytearray()
            for entry in dated:
                dt = (
                    _varint_field(1, entry["packed_date"])
                    + _varint_field(2, entry["epoch"])
                    + _varint_field(3, entry["provider"])
                )
                dates_layer += _bytes_field(1, dt)
            layer3 = _varint_field(1, 3) + _bytes_field(4, bytes(dates_layer))
            node_proto += _bytes_field(3, layer3)

        group = _varint_field(3, subindex) + _bytes_field(4, bytes(node_proto))
        pkt += _group_field(2, group)

    packed = _pack_zlib(bytes(pkt))
    return _keyhole_xor(key, packed)


class _MockGeoInterface:
    """Minimal object implementing the Shapely/GeoPandas __geo_interface__ protocol."""

    def __init__(self, geojson_dict: dict) -> None:
        self._geojson = geojson_dict

    @property
    def __geo_interface__(self) -> dict:
        return self._geojson


class _MockKeyholeServer:
    """Local HTTP mock server speaking the encrypted Google Earth TimeMachine wire protocol."""

    def __init__(self) -> None:
        self.key = bytes([(i * 37 + 13) & 0xFF for i in range(1024)])
        self.root_epoch = 100
        self.providers = {10: "MockSat Earth Imagery"}
        self.routes: dict[str, bytes] = {}
        self.request_counts: dict[str, int] = {}

        # Target region: around (lon=10.0, lat=20.0) at zoom 2 and zoom 3 (fits cleanly in root packet "0"!)
        # Root packet "0" holds all paths with len <= 4 (zoom 0..3).
        # Let's populate ALL zoom-2 tiles covering the positive quadrant + specific zoom-3 tiles
        # so bbox/polygon/XYZ tests hit real encrypted tiles!
        self.date_old = _pack_date(2018, 6, 15)
        self.date_new = _pack_date(2020, 5, 15)
        self.date_default = _pack_date(2022, 8, 1)

        self.jpeg_red = _make_solid_jpeg((220, 40, 30))
        self.jpeg_blue = _make_solid_jpeg((30, 80, 220))
        self.jpeg_green = _make_solid_jpeg((30, 200, 70))

        # Populate zoom 2 tiles covering lon [0, 180], lat [0, 90] and zoom 3 tiles in lon [0, 90], lat [0, 90]
        nodes: list[dict] = []
        z2_tiles = gehi.aoi_to_tiles((0.0, 0.0, 90.0, 85.0), 2)
        for t in z2_tiles:
            path = t["path"]
            nodes.append(
                {
                    "path": path,
                    "cache_node_epoch": 0,
                    "default_imagery_epoch": 77,
                    "dated": [
                        {"packed_date": self.date_old, "epoch": 11, "provider": 10},
                        {"packed_date": self.date_new, "epoch": 12, "provider": 10},
                        {"packed_date": self.date_default, "epoch": 0, "provider": 0},
                    ],
                }
            )
            self.routes[f"/flatfile?db=tm&f1-{path}-i.11-{self.date_old:x}"] = (
                _keyhole_xor(self.key, self.jpeg_blue)
            )
            self.routes[f"/flatfile?db=tm&f1-{path}-i.12-{self.date_new:x}"] = (
                _keyhole_xor(self.key, self.jpeg_red)
            )
            self.routes[f"/flatfile?f1-{path}-i.77"] = _keyhole_xor(
                self.key, self.jpeg_green
            )

        z3_tiles = gehi.aoi_to_tiles((0.0, 0.0, 90.0, 85.0), 3)
        for t in z3_tiles:
            path = t["path"]
            nodes.append(
                {
                    "path": path,
                    "cache_node_epoch": 0,
                    "default_imagery_epoch": 88,
                    "dated": [
                        {"packed_date": self.date_old, "epoch": 21, "provider": 10},
                        {"packed_date": self.date_new, "epoch": 22, "provider": 10},
                    ],
                }
            )
            self.routes[f"/flatfile?db=tm&f1-{path}-i.21-{self.date_old:x}"] = (
                _keyhole_xor(self.key, self.jpeg_blue)
            )
            self.routes[f"/flatfile?db=tm&f1-{path}-i.22-{self.date_new:x}"] = (
                _keyhole_xor(self.key, self.jpeg_red)
            )

        self.routes["/dbRoot.v5?db=tm&hl=en&gl=us&output=proto"] = _build_mock_dbroot(
            self.key, self.root_epoch, self.providers
        )
        self.routes[f"/flatfile?db=tm&qp-0-q.{self.root_epoch}"] = _build_mock_packet(
            self.key, self.root_epoch, nodes
        )

        server_self = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                target = self.path
                server_self.request_counts[target] = (
                    server_self.request_counts.get(target, 0) + 1
                )
                payload = server_self.routes.get(target)
                if payload is None:
                    self.send_response(404)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                return

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        host, port = self._httpd.server_address
        self.base_url = f"http://{host}:{port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


# ---------------------------------------------------------------------------
# Unit & Integration Tests
# ---------------------------------------------------------------------------


class TestOfflineMathAndAoi(unittest.TestCase):
    def test_lonlat_path_rowcol_roundtrip(self) -> None:
        tile = gehi.lonlat_to_tile(116.397, 39.908, 15)
        self.assertEqual(tile["level"], 15)
        self.assertEqual(len(tile["path"]), 16)
        self.assertTrue(tile["path"].startswith("0"))
        self.assertIn("bounds", tile)
        self.assertIn("center", tile)

        by_path = gehi.tile_from_path(tile["path"])
        by_rc = gehi.tile_from_row_col(tile["row"], tile["col"], tile["level"])
        self.assertEqual(by_path["path"], tile["path"])
        self.assertEqual(by_rc["path"], tile["path"])
        self.assertEqual(by_rc["subindex"], tile["subindex"])

        b = tile["bounds"]
        self.assertLessEqual(b["west"], 116.397)
        self.assertGreaterEqual(b["east"], 116.397)
        self.assertLessEqual(b["south"], 39.908)
        self.assertGreaterEqual(b["north"], 39.908)

    def test_aoi_parsing_all_formats(self) -> None:
        bbox = (116.38, 39.90, 116.41, 39.92)
        tiles_tuple = gehi.aoi_to_tiles(bbox, 13)
        self.assertGreater(len(tiles_tuple), 0)

        # List
        tiles_list = gehi.aoi_to_tiles(list(bbox), 13)
        self.assertEqual(
            [t["path"] for t in tiles_list], [t["path"] for t in tiles_tuple]
        )

        # Comma-separated bbox string
        tiles_str = gehi.aoi_to_tiles("116.38,39.90,116.41,39.92", 13)
        self.assertEqual(
            [t["path"] for t in tiles_str], [t["path"] for t in tiles_tuple]
        )

        # Polygon GeoJSON dict, GeoJSON str, WKT str, __geo_interface__, and files
        polygon_geojson = {
            "type": "Polygon",
            "coordinates": [
                [
                    [116.38, 39.90],
                    [116.41, 39.90],
                    [116.41, 39.92],
                    [116.38, 39.92],
                    [116.38, 39.90],
                ]
            ],
        }
        tiles_gj_dict = gehi.aoi_to_tiles(polygon_geojson, 13)
        self.assertEqual(
            [t["path"] for t in tiles_gj_dict], [t["path"] for t in tiles_tuple]
        )

        tiles_gj_str = gehi.aoi_to_tiles(json.dumps(polygon_geojson), 13)
        self.assertEqual(
            [t["path"] for t in tiles_gj_str], [t["path"] for t in tiles_tuple]
        )

        wkt = "POLYGON((116.38 39.90, 116.41 39.90, 116.41 39.92, 116.38 39.92, 116.38 39.90))"
        tiles_wkt = gehi.aoi_to_tiles(wkt, 13)
        self.assertEqual(
            [t["path"] for t in tiles_wkt], [t["path"] for t in tiles_tuple]
        )

        mock_shapely = _MockGeoInterface(polygon_geojson)
        tiles_geo_iface = gehi.aoi_to_tiles(mock_shapely, 13)
        self.assertEqual(
            [t["path"] for t in tiles_geo_iface], [t["path"] for t in tiles_tuple]
        )

        with tempfile.TemporaryDirectory() as tmp:
            gj_path = Path(tmp) / "aoi.geojson"
            gj_path.write_text(json.dumps(polygon_geojson), encoding="utf-8")
            tiles_file = gehi.aoi_to_tiles(gj_path, 13)
            self.assertEqual(
                [t["path"] for t in tiles_file], [t["path"] for t in tiles_tuple]
            )

            wkt_path = Path(tmp) / "aoi.wkt"
            wkt_path.write_text(wkt, encoding="utf-8")
            tiles_wkt_file = gehi.aoi_to_tiles(str(wkt_path), 13)
            self.assertEqual(
                [t["path"] for t in tiles_wkt_file], [t["path"] for t in tiles_tuple]
            )

    def test_tiles_to_packet_prefixes(self) -> None:
        t1 = gehi.lonlat_to_tile(116.397, 39.908, 15)
        t2 = gehi.lonlat_to_tile(116.398, 39.908, 15)
        prefixes = gehi.tiles_to_packet_prefixes([t1["path"], t2["path"]])
        self.assertEqual(prefixes[0], "0")
        self.assertEqual(prefixes[1], t1["path"][:4])
        self.assertEqual(prefixes[2], t1["path"][:8])
        self.assertEqual(prefixes[3], t1["path"][:12])
        self.assertEqual(len(prefixes), len(set(prefixes)))

        # Also accepts tile dicts directly from aoi_to_tiles
        prefixes_from_dicts = gehi.tiles_to_packet_prefixes([t1, t2])
        self.assertEqual(prefixes_from_dicts, prefixes)
        self.assertEqual(gehi.tiles_to_packet_prefixes([]), [])


class TestExceptionsAndCacheModes(unittest.TestCase):
    def test_exception_hierarchy_and_lat_lon_swap(self) -> None:
        subclasses = [
            gehi.InvalidInputError,
            gehi.NoDataError,
            gehi.BudgetExceededError,
            gehi.RateLimitedError,
            gehi.NetworkError,
            gehi.ProtocolError,
            gehi.IoError,
            gehi.CancelledError,
        ]
        for cls in subclasses:
            self.assertTrue(issubclass(cls, gehi.GehiError))
            self.assertTrue(issubclass(cls, Exception))

        with self.assertRaises(gehi.InvalidInputError) as ctx:
            gehi.lonlat_to_tile(39.908, 116.397, 15)
        exc = ctx.exception
        self.assertIsInstance(exc, gehi.GehiError)
        self.assertEqual(exc.code, "GEHI_INVALID_INPUT")
        self.assertFalse(exc.retryable)
        self.assertIn("swap", exc.hint.lower())

        with self.assertRaises(gehi.InvalidInputError):
            gehi.aoi_to_tiles((39.90, 116.38, 39.92, 116.41), 12)

        with self.assertRaises(gehi.InvalidInputError):
            gehi.Client(cache_mode="invalid_mode")

        with self.assertRaises(gehi.InvalidInputError):
            gehi.Client(base_url_override="http://127.0.0.1:12345")

    def test_default_meta_only_cache_has_no_tiles_sqlite(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cache_dir = Path(tmp) / "cache_meta"
            with gehi.Client(cache_dir=cache_dir) as client:
                stats = client.cache_stats()
                self.assertEqual(stats["mode"], "meta_only")
                self.assertIsNotNone(stats["l2_meta"])
                self.assertIsNone(stats["l3_tiles"])
            self.assertTrue((cache_dir / "meta.sqlite").exists())
            self.assertFalse((cache_dir / "tiles.sqlite").exists())

    def test_cache_mode_off_and_full(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            off_dir = Path(tmp) / "cache_off"
            with gehi.Client(cache_dir=off_dir, cache_mode="off") as client:
                stats = client.cache_stats()
                self.assertEqual(stats["mode"], "off")
                self.assertIsNone(stats["l2_meta"])
                self.assertIsNone(stats["l3_tiles"])
            self.assertFalse((off_dir / "meta.sqlite").exists())
            self.assertFalse((off_dir / "tiles.sqlite").exists())

            full_dir = Path(tmp) / "cache_full"
            with gehi.Client(cache_dir=full_dir, cache_mode="full") as client:
                stats = client.cache_stats()
                self.assertEqual(stats["mode"], "full")
                self.assertIsNotNone(stats["l2_meta"])
                self.assertIsNotNone(stats["l3_tiles"])
            self.assertTrue((full_dir / "meta.sqlite").exists())
            self.assertTrue((full_dir / "tiles.sqlite").exists())


class TestMockServerEndToEnd(unittest.TestCase):
    server: _MockKeyholeServer

    @classmethod
    def setUpClass(cls) -> None:
        cls.server = _MockKeyholeServer()

    @classmethod
    def tearDownClass(cls) -> None:
        cls.server.close()

    def _make_client(self, cache_dir: Path, cache_mode: str = "meta") -> gehi.Client:
        return gehi.Client(
            cache_dir=cache_dir,
            cache_mode=cache_mode,
            allow_custom_hosts=True,
            base_url_override=self.server.base_url,
            timeout_secs=10.0,
        )

    def test_tier1_tier2_tier3_mock_server_flow(self) -> None:
        aoi = (10.0, 10.0, 40.0, 40.0)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cache_dir = tmp_path / "cache"
            with self._make_client(cache_dir) as client:
                # 1. doctor & dbroot_info & provider_copyright
                doc = client.doctor()
                self.assertTrue(doc["healthy"])
                self.assertEqual(doc["dbroot"]["quadtree_version"], 100)
                self.assertEqual(client.provider_copyright(10), "MockSat Earth Imagery")

                dbroot = client.dbroot_info()
                self.assertEqual(dbroot["quadtree_version"], 100)
                self.assertTrue(dbroot["from_cache"])

                # 2. query_point
                qp = client.query_point(20.0, 20.0, 2, 3)
                self.assertIn("2020-05-15", qp["all_dates"])
                self.assertIn("2018-06-15", qp["all_dates"])
                self.assertEqual(len(qp["per_zoom"]), 2)

                # 3. query_availability (with min_coverage & GeoJSON)
                avail = client.query_availability(
                    aoi,
                    3,
                    date_from="2018-01-01",
                    date_to="2021-01-01",
                    min_coverage=0.5,
                    include_geojson=True,
                )
                self.assertGreater(avail["total_tiles"], 0)
                self.assertEqual(avail["geojson"]["type"], "FeatureCollection")
                dates_found = [d["date"] for d in avail["dates"]]
                self.assertIn("2020-05-15", dates_found)

                # 4. plan (dry-run)
                plan = client.plan(aoi, 3, "2020-05-15")
                self.assertEqual(plan["resolved_tiles"], plan["total_tiles"])
                self.assertFalse(plan["budget_exceeded"])

                # 5. resolve_tiles + fetch_tiles (raw + decoded NumPy)
                plans = client.resolve_tiles(aoi, 3, "2020-05-15")
                self.assertGreater(len(plans), 0)
                self.assertEqual(plans[0]["record"]["date"], "2020-05-15")

                fetched_raw = client.fetch_tiles(plans, decode=False)
                self.assertEqual(len(fetched_raw), len(plans))
                self.assertIsInstance(fetched_raw[0]["jpeg"], bytes)
                self.assertTrue(fetched_raw[0]["jpeg"].startswith(b"\xff\xd8"))
                self.assertIsNone(fetched_raw[0]["array"])

                fetched_dec = client.fetch_tiles(plans, decode=True)
                arr_tile = fetched_dec[0]["array"]
                self.assertIsInstance(arr_tile, np.ndarray)
                self.assertEqual(arr_tile.shape, (256, 256, 3))
                self.assertEqual(arr_tile.dtype, np.uint8)
                # 2020-05-15 served red JPEG ~(220, 40, 30)
                self.assertGreater(int(arr_tile[128, 128, 0]), 180)
                self.assertLess(int(arr_tile[128, 128, 2]), 80)

                # 6. read_array (RGBA and RGB)
                arr_rgba, meta_rgba = client.read_array(
                    aoi, 3, datetime.date(2020, 5, 15), alpha=True
                )
                self.assertIsInstance(arr_rgba, np.ndarray)
                self.assertEqual(arr_rgba.ndim, 3)
                self.assertEqual(arr_rgba.shape, (meta_rgba["height"], meta_rgba["width"], 4))
                self.assertEqual(arr_rgba.dtype, np.uint8)
                self.assertEqual(meta_rgba["crs"], "EPSG:4326")
                self.assertEqual(len(meta_rgba["geotransform"]), 6)
                self.assertEqual(meta_rgba["actual_dates"], ["2020-05-15"])
                self.assertTrue(np.all(arr_rgba[:, :, 3] == 255))
                self.assertGreater(int(arr_rgba[:, :, 0].mean()), 180)

                arr_rgb, meta_rgb = client.read_array(
                    aoi, 3, "2018-06-15", alpha=False
                )
                self.assertEqual(arr_rgb.shape, (meta_rgb["height"], meta_rgb["width"], 3))
                self.assertEqual(arr_rgb.dtype, np.uint8)
                # 2018-06-15 served blue JPEG ~(30, 80, 220)
                self.assertGreater(int(arr_rgb[:, :, 2].mean()), 180)

                # 7. render_xyz_tile (z=2, x=2, y=1 covers lon [0, 90], lat [0, ~66.5])
                xyz_arr, png_bytes, xyz_meta = client.render_xyz_tile(
                    "2020-05-15", 2, 2, 1
                )
                self.assertIsInstance(xyz_arr, np.ndarray)
                self.assertEqual(xyz_arr.shape, (256, 256, 4))
                self.assertEqual(xyz_arr.dtype, np.uint8)
                self.assertTrue(png_bytes.startswith(b"\x89PNG\r\n\x1a\n"))
                self.assertGreater(xyz_meta["source_tiles"], 0)
                self.assertIn("2020-05-15", xyz_meta["actual_dates"])

                # 7b. Interactive 512px JPEG XYZ tile + identify_point + inspect_viewport + render_point_patch
                xyz512_arr, jpg512_bytes, xyz512_meta = client.render_xyz_tile(
                    "2020-05-15",
                    2,
                    2,
                    1,
                    tile_size=512,
                    output_format="jpeg",
                    jpeg_quality=88,
                    fallback_levels=4,
                )
                self.assertEqual(xyz512_arr.shape, (512, 512, 4))
                self.assertTrue(jpg512_bytes.startswith(b"\xff\xd8"))
                self.assertEqual(xyz512_meta["content_type"], "image/jpeg")
                self.assertEqual(xyz512_meta["tile_size"], 512)

                ident = client.identify_point(45.0, 45.0, 3, date="2020-05-15")
                self.assertTrue(ident["found"])
                self.assertEqual(ident["actual_date"], "2020-05-15")

                qa = client.inspect_viewport(aoi, 3, date="2020-05-15")
                self.assertGreater(qa["resolved_tiles"], 0)
                self.assertEqual(qa["geojson"]["type"], "FeatureCollection")

                patch_bytes, patch_meta = client.render_point_patch(
                    45.0, 45.0, 3, size=128, date="2020-05-15", output_format="jpeg"
                )
                self.assertTrue(patch_bytes.startswith(b"\xff\xd8"))
                self.assertEqual(patch_meta["width"], 128)
                self.assertEqual(patch_meta["height"], 128)

                # 8. download_geotiff with progress_cb, world_file, preview_png, provenance_json
                out_tif = tmp_path / "out.tif"
                preview_png = tmp_path / "preview.png"
                events: list[dict] = []
                report = client.download_geotiff(
                    aoi,
                    3,
                    "2020-05-15",
                    out_tif,
                    world_file=True,
                    preview_png=preview_png,
                    provenance_json=True,
                    progress_cb=events.append,
                )
                self.assertTrue(out_tif.exists())
                self.assertEqual(report["bands"], 3)  # v0.2 unified default: alpha=False
                self.assertTrue(preview_png.exists())
                self.assertTrue(Path(report["world_file_path"]).exists())
                self.assertTrue(Path(report["provenance_path"]).exists())
                self.assertGreater(len(events), 0)
                self.assertEqual(events[-1]["phase"], "completed")

                # Callback error preservation: original Python exception must NOT be swallowed as CancelledError
                def _failing_cb(_ev: dict) -> None:
                    raise ValueError("custom callback boom")

                with self.assertRaises(ValueError) as cb_ctx:
                    client.download_geotiff(
                        aoi,
                        3,
                        "2020-05-15",
                        tmp_path / "aborted.tif",
                        progress_cb=_failing_cb,
                    )
                self.assertIn("custom callback boom", str(cb_ctx.exception))

                # overwrite=False must refuse to overwrite existing GeoTIFF
                with self.assertRaises(gehi.InvalidInputError):
                    client.download_geotiff(aoi, 3, "2020-05-15", out_tif, overwrite=False)

                # 9. download_batch + JobLedger + resume
                batch_out = tmp_path / "batch_1.tif"
                job_dir = tmp_path / "batch_job"
                batch_tasks = [
                    {
                        "id": "job1",
                        "aoi": aoi,
                        "zoom": 2,
                        "date": "2022-08-01",
                        "out_path": batch_out,
                    }
                ]
                batch_res = client.download_batch(batch_tasks, job_dir=job_dir)
                self.assertEqual(len(batch_res), 1)
                self.assertIsNone(batch_res[0].get("error"))
                self.assertIn("report", batch_res[0])
                self.assertEqual(batch_res[0]["report"]["bands"], 3)
                self.assertTrue(batch_out.exists())
                self.assertTrue((job_dir / "job_state.jsonl").exists())
                self.assertTrue((job_dir / "failed_tasks.csv").exists())

                # Resume skips already-completed task cleanly even with overwrite=False
                resumed = client.download_batch(batch_tasks, job_dir=job_dir, resume=True)
                self.assertEqual(len(resumed), 1)
                self.assertIsNone(resumed[0].get("error"))

                # 10. dump_tiles (default + custom format_template + traversal rejection)
                dump_dir = tmp_path / "dumped"
                dump_rep = client.dump_tiles(aoi, 2, "2020-05-15", dump_dir)
                self.assertGreater(dump_rep["written_tiles"], 0)
                self.assertTrue((dump_dir / "manifest.json").exists())

                dump_custom = tmp_path / "dumped_custom"
                dump_custom_rep = client.dump_tiles(
                    aoi,
                    2,
                    "2020-05-15",
                    dump_custom,
                    format_template="{date}/{z}_{col}_{row}.jpg",
                )
                self.assertGreater(dump_custom_rep["written_tiles"], 0)
                self.assertTrue((dump_custom / "2020-05-15").is_dir())

                with self.assertRaises(gehi.InvalidInputError):
                    client.dump_tiles(
                        aoi, 2, "2020-05-15", tmp_path / "bad_dump", format_template="../evil.jpg"
                    )

                # 11. Tier 3: get_packet, fetch_raw_tile, metrics, cache_prune, cache_clear, flush
                pkt = client.get_packet("0", 100)
                self.assertEqual(pkt["packet_epoch"], 100)
                self.assertGreater(len(pkt["nodes"]), 0)

                sample_path = plans[0]["target_tile"]["path"]
                raw_jpeg = client.fetch_raw_tile(sample_path, 22, date="2020-05-15")
                self.assertTrue(raw_jpeg.startswith(b"\xff\xd8"))

                metrics = client.metrics()
                self.assertGreaterEqual(metrics["tile_requests_http"], 1)

                prune_rep = client.cache_prune(1024 * 1024)
                self.assertIn("remaining_bytes", prune_rep)
                client.cache_clear("negative")
                client.flush()

            # Verify default CacheMode::MetaOnly NEVER created tiles.sqlite even after full downloads
            self.assertTrue((cache_dir / "meta.sqlite").exists())
            self.assertFalse((cache_dir / "tiles.sqlite").exists())


# ---------------------------------------------------------------------------
# v0.2 Tests: Unified Defaults, Vector Readers, Catalog/Selection, Packaging,
# and Esri Wayback Mock Server
# ---------------------------------------------------------------------------


def _write_minimal_shapefile(base_path: Path) -> Path:
    """Writes a minimal valid ESRI Polygon Shapefile (.shp + .shx + .dbf + .prj) in WGS84."""
    ring = [
        (10.0, 10.0),
        (20.0, 10.0),
        (20.0, 20.0),
        (10.0, 20.0),
        (10.0, 10.0),
    ]
    # Polygon shape record content (little-endian)
    # shape_type(5), bbox(4*f64), num_parts(1), num_points(5), parts[0]=0, points(5*2*f64)
    rec_content = bytearray()
    rec_content += struct.pack("<i4d2i", 5, 10.0, 10.0, 20.0, 20.0, 1, len(ring))
    rec_content += struct.pack("<i", 0)
    for x, y in ring:
        rec_content += struct.pack("<2d", x, y)

    rec_words = len(rec_content) // 2
    shp_file_len_words = 50 + 4 + rec_words
    shp_header = struct.pack(
        ">7i", 9994, 0, 0, 0, 0, 0, shp_file_len_words
    ) + struct.pack("<2i8d", 1000, 5, 10.0, 10.0, 20.0, 20.0, 0.0, 0.0, 0.0, 0.0)
    shp_bytes = shp_header + struct.pack(">2i", 1, rec_words) + bytes(rec_content)
    shp_path = base_path.with_suffix(".shp")
    shp_path.write_bytes(shp_bytes)

    shx_file_len_words = 50 + 4
    shx_header = struct.pack(
        ">7i", 9994, 0, 0, 0, 0, 0, shx_file_len_words
    ) + struct.pack("<2i8d", 1000, 5, 10.0, 10.0, 20.0, 20.0, 0.0, 0.0, 0.0, 0.0)
    shx_bytes = shx_header + struct.pack(">2i", 50, rec_words)
    base_path.with_suffix(".shx").write_bytes(shx_bytes)

    # Minimal dBASE III file with 1 character field "SITE_ID" (len 10) and 1 record "SHP_SITE_1"
    header_len = 32 + 32 + 1
    rec_len = 1 + 10
    dbf = bytearray()
    dbf += struct.pack("<BBBBIHH20x", 3, 25, 1, 1, 1, header_len, rec_len)
    field_name = b"SITE_ID\x00\x00\x00\x00"
    dbf += struct.pack("<11sc4xBB14x", field_name, b"C", 10, 0)
    dbf += b"\x0d"
    dbf += b" " + b"SHP_SITE_1"
    dbf += b"\x1a"
    base_path.with_suffix(".dbf").write_bytes(bytes(dbf))

    prj_wkt = (
        'GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",'
        'SPHEROID["WGS_1984",6378137.0,298.257223563]],'
        'PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]]'
    )
    base_path.with_suffix(".prj").write_text(prj_wkt, encoding="utf-8")
    return shp_path


def _write_minimal_vector_gpkg(path: Path) -> Path:
    """Writes a minimal valid OGC GeoPackage vector layer with 1 WGS84 Polygon."""
    conn = sqlite3.connect(str(path))
    cur = conn.cursor()
    cur.execute("PRAGMA application_id = 1196444487")
    cur.execute("PRAGMA user_version = 10200")
    cur.executescript(
        """
        CREATE TABLE gpkg_spatial_ref_sys (
            srs_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL PRIMARY KEY,
            organization TEXT NOT NULL,
            organization_coordsys_id INTEGER NOT NULL,
            definition TEXT NOT NULL,
            description TEXT
        );
        INSERT INTO gpkg_spatial_ref_sys VALUES
            ('WGS 84', 4326, 'EPSG', 4326, 'GEOGCS["WGS 84"]', '');
        CREATE TABLE gpkg_contents (
            table_name TEXT NOT NULL PRIMARY KEY,
            data_type TEXT NOT NULL,
            identifier TEXT,
            description TEXT DEFAULT '',
            last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE,
            srs_id INTEGER
        );
        CREATE TABLE gpkg_geometry_columns (
            table_name TEXT NOT NULL,
            column_name TEXT NOT NULL,
            geometry_type_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL,
            z TINYINT NOT NULL,
            m TINYINT NOT NULL,
            CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name)
        );
        CREATE TABLE sites (
            fid INTEGER PRIMARY KEY AUTOINCREMENT,
            site_code TEXT,
            geom BLOB
        );
        INSERT INTO gpkg_contents (table_name, data_type, identifier, min_x, min_y, max_x, max_y, srs_id)
            VALUES ('sites', 'features', 'sites', 10.0, 10.0, 20.0, 20.0, 4326);
        INSERT INTO gpkg_geometry_columns VALUES ('sites', 'geom', 'POLYGON', 4326, 0, 0);
        """
    )
    # GeoPackage Binary Geometry Header: magic 'GP', version 0, flags=1 (little endian, no envelope), srs_id=4326
    gp_header = struct.pack("<2sBBi", b"GP", 0, 1, 4326)
    # WKB Polygon (little endian: byte_order=1, type=3, num_rings=1, num_pts=5, coords)
    pts = [(10.0, 10.0), (20.0, 10.0), (20.0, 20.0), (10.0, 20.0), (10.0, 10.0)]
    wkb = bytearray(struct.pack("<BIII", 1, 3, 1, len(pts)))
    for x, y in pts:
        wkb += struct.pack("<2d", x, y)
    cur.execute("INSERT INTO sites (site_code, geom) VALUES (?, ?)", ("GPKG_SITE_1", gp_header + bytes(wkb)))
    conn.commit()
    conn.close()
    return path


class _MockWaybackServer:
    """Local HTTP mock server speaking the Esri World Imagery Wayback config/tilemap/tile API."""

    def __init__(self) -> None:
        self.jpeg_2020 = _make_solid_jpeg((190, 60, 40))
        self.jpeg_2022 = _make_solid_jpeg((40, 170, 90))
        self.request_counts: dict[str, int] = {}

        server_self = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                target = self.path
                server_self.request_counts[target] = (
                    server_self.request_counts.get(target, 0) + 1
                )
                if target == "/waybackconfig.json":
                    cfg = {
                        "100": {
                            "itemTitle": "World Imagery (Wayback 2020-05-15)",
                            "itemURL": f"{server_self.base_url}/tile/100/{{level}}/{{row}}/{{col}}",
                        },
                        "200": {
                            "itemTitle": "World Imagery (Wayback 2022-08-01)",
                            "itemURL": f"{server_self.base_url}/tile/200/{{level}}/{{row}}/{{col}}",
                        },
                    }
                    payload = json.dumps(cfg).encode("utf-8")
                    self._send_bytes(200, payload, "application/json")
                    return
                if target.startswith("/tilemap/200/"):
                    self._send_bytes(200, b'{"data":[1],"select":[200]}', "application/json")
                    return
                if target.startswith("/tilemap/100/"):
                    self._send_bytes(200, b'{"data":[1],"select":[100]}', "application/json")
                    return
                if target.startswith("/tile/200/"):
                    self._send_bytes(200, server_self.jpeg_2022, "image/jpeg")
                    return
                if target.startswith("/tile/100/"):
                    self._send_bytes(200, server_self.jpeg_2020, "image/jpeg")
                    return
                self._send_bytes(404, b"", "text/plain")

            def _send_bytes(self, status: int, body: bytes, ctype: str) -> None:
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if body:
                    self.wfile.write(body)

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                return

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        host, port = self._httpd.server_address
        self.base_url = f"http://{host}:{port}"
        self.config_url = f"{self.base_url}/waybackconfig.json"
        self.tilemap_base_url = f"{self.base_url}/tilemap"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


class TestV02DefaultsAndConfig(unittest.TestCase):
    def test_version_and_unified_client_knobs(self) -> None:
        pyproj = Path(__file__).resolve().parents[2] / "pyproject.toml"
        if pyproj.is_file():
            m = re.search(r'(?ms)^\[project\].*?^version\s*=\s*"([^"]+)"', pyproj.read_text(encoding="utf-8"))
            self.assertIsNotNone(m)
            assert m is not None
            self.assertEqual(gehi.__version__, m.group(1))
        else:
            self.assertRegex(gehi.__version__, r"^\d+\.\d+\.\d+")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            proxy_txt = tmp_path / "proxies.txt"
            proxy_txt.write_text("# comment\nhttp://127.0.0.1:18080\n", encoding="utf-8")

            with gehi.Client(
                cache_dir=tmp_path / "cache",
                proxy_file=proxy_txt,
                include_direct=True,
                disable_system_proxy=True,
                max_raster_mb=256,
                max_retries=2,
                max_rps=100.0,
            ) as client:
                rep = repr(client)
                self.assertIn("egresses=2", rep)
                self.assertIn("disable_system_proxy=true", rep)

            with self.assertRaises(gehi.InvalidInputError):
                gehi.Client(max_raster_mb=0)
            with self.assertRaises(gehi.InvalidInputError):
                gehi.Client(max_rps=0.0)
            with self.assertRaises(gehi.InvalidInputError):
                gehi.Client(wayback_config_url="http://127.0.0.1:9999/waybackconfig.json")


class TestV02VectorReaders(unittest.TestCase):
    def test_read_features_kml_kmz_shp_gpkg(self) -> None:
        kml_text = """<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
  <Document>
    <Placemark>
      <name>KML_SITE_1</name>
      <Polygon>
        <outerBoundaryIs>
          <LinearRing>
            <coordinates>10,10,0 20,10,0 20,20,0 10,20,0 10,10,0</coordinates>
          </LinearRing>
        </outerBoundaryIs>
      </Polygon>
    </Placemark>
  </Document>
</kml>"""
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)

            # KML
            kml_path = tmp_path / "site.kml"
            kml_path.write_text(kml_text, encoding="utf-8")
            kml_feats = gehi.read_features(kml_path)
            self.assertEqual(len(kml_feats), 1)
            self.assertEqual(kml_feats[0]["id"], "KML_SITE_1")
            self.assertEqual(kml_feats[0]["geometry"]["type"], "Polygon")
            self.assertAlmostEqual(kml_feats[0]["bounds"]["west"], 10.0)

            # KMZ
            kmz_path = tmp_path / "site.kmz"
            with zipfile.ZipFile(kmz_path, "w") as zf:
                zf.writestr("doc.kml", kml_text)
            kmz_feats = gehi.read_features(kmz_path)
            self.assertEqual(len(kmz_feats), 1)
            self.assertEqual(kmz_feats[0]["id"], "KML_SITE_1")

            # SHP
            shp_path = _write_minimal_shapefile(tmp_path / "sites")
            shp_feats = gehi.read_features(shp_path, id_field="SITE_ID")
            self.assertEqual(len(shp_feats), 1)
            self.assertEqual(shp_feats[0]["id"], "SHP_SITE_1")
            self.assertAlmostEqual(shp_feats[0]["bounds"]["east"], 20.0)

            # GPKG
            gpkg_path = _write_minimal_vector_gpkg(tmp_path / "sites.gpkg")
            gpkg_feats = gehi.read_features(gpkg_path, id_field="site_code")
            self.assertEqual(len(gpkg_feats), 1)
            self.assertEqual(gpkg_feats[0]["id"], "GPKG_SITE_1")
            self.assertAlmostEqual(gpkg_feats[0]["bounds"]["north"], 20.0)

            # aoi_to_tiles also accepts .kml / .shp / .gpkg directly
            self.assertGreater(len(gehi.aoi_to_tiles(kml_path, 3)), 0)
            self.assertGreater(len(gehi.aoi_to_tiles(shp_path, 3)), 0)
            self.assertGreater(len(gehi.aoi_to_tiles(gpkg_path, 3)), 0)

    def test_features_from_geodataframe_helper(self) -> None:
        class _FakeGeom:
            is_empty = False
            bounds = (10.0, 10.0, 20.0, 20.0)

            @property
            def __geo_interface__(self) -> dict:
                return {
                    "type": "Polygon",
                    "coordinates": [[[10, 10], [20, 10], [20, 20], [10, 20], [10, 10]]],
                }

        class _FakeGdf:
            crs = None
            columns = ["plot_id", "crop", "geometry"]

            class _GeomSeries:
                name = "geometry"

            geometry = _GeomSeries()

            def iterrows(self):
                yield 0, {"plot_id": "PLOT_A", "crop": "wheat", "geometry": _FakeGeom()}

        feats = gehi.features_from_geodataframe(_FakeGdf(), id_field="plot_id")
        self.assertEqual(len(feats), 1)
        self.assertEqual(feats[0]["id"], "PLOT_A")
        self.assertEqual(feats[0]["properties"]["crop"], "wheat")
        self.assertEqual(feats[0]["geometry"]["type"], "Polygon")


class TestV02CatalogPackAndWayback(unittest.TestCase):
    ge_server: _MockKeyholeServer
    wb_server: _MockWaybackServer

    @classmethod
    def setUpClass(cls) -> None:
        cls.ge_server = _MockKeyholeServer()
        cls.wb_server = _MockWaybackServer()

    @classmethod
    def tearDownClass(cls) -> None:
        cls.ge_server.close()
        cls.wb_server.close()

    def _make_client(self, cache_dir: Path) -> gehi.Client:
        return gehi.Client(
            cache_dir=cache_dir,
            allow_custom_hosts=True,
            disable_system_proxy=True,
            base_url_override=self.ge_server.base_url,
            wayback_config_url=self.wb_server.config_url,
            wayback_tilemap_base_url=self.wb_server.tilemap_base_url,
            timeout_secs=10.0,
        )

    def test_catalog_csv_matrix_selection_and_batch(self) -> None:
        features = [
            {"id": "site_a", "aoi": (10.0, 10.0, 30.0, 30.0)},
            {"id": "site_b", "aoi": (40.0, 10.0, 60.0, 30.0)},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            cat_csv = tmp_path / "catalog.csv"
            mat_csv = tmp_path / "matrix.csv"
            out_dir = tmp_path / "out_batch"

            with self._make_client(tmp_path / "cache") as client:
                cat = client.query_catalog(
                    features,
                    zoom=3,
                    source="google",
                    min_coverage=0.5,
                    out_csv=cat_csv,
                    out_matrix=mat_csv,
                )
                self.assertEqual(cat["feature_count"], 2)
                self.assertGreaterEqual(len(cat["entries"]), 4)
                self.assertTrue(cat_csv.exists())
                self.assertTrue(mat_csv.exists())

                # compile_selection from catalog dict + features
                tasks = client.compile_selection(
                    cat,
                    rules=[{"kind": "exact_dates", "dates": ["2020-05-15"]}],
                    features=features,
                    out_dir=out_dir,
                )
                self.assertEqual(len(tasks), 2)
                res = client.download_batch(tasks, job_dir=tmp_path / "ledger")
                self.assertEqual(len(res), 2)
                for r in res:
                    self.assertIsNone(r.get("error"))
                    self.assertTrue(Path(r["out_path"]).exists())

                # Mark 1 row select=1 in catalog.csv and compile_from_catalog_csv
                with cat_csv.open("r", encoding="utf-8", newline="") as f:
                    rows = list(csv.DictReader(f))
                rows[0]["select"] = "1"
                with cat_csv.open("w", encoding="utf-8", newline="") as f:
                    w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
                    w.writeheader()
                    w.writerows(rows)

                csv_tasks = client.compile_from_catalog_csv(
                    cat_csv, features, 3, tmp_path / "from_csv"
                )
                self.assertEqual(len(csv_tasks), 1)
                self.assertEqual(csv_tasks[0]["zoom"], 3)

    def test_pack_gpkg_mbtiles_and_overviews(self) -> None:
        aoi = (10.0, 10.0, 40.0, 40.0)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            with self._make_client(tmp_path / "cache") as client:
                # 1. Google -> lossless GeoPackage (.gpkg)
                gpkg_path = tmp_path / "ge.gpkg"
                gpkg_rep = client.download_geotiff(
                    aoi, 3, "2020-05-15", gpkg_path, pack="gpkg"
                )
                self.assertTrue(gpkg_path.exists())
                self.assertGreater(gpkg_rep["total_tiles"], 0)
                conn = sqlite3.connect(str(gpkg_path))
                app_id = conn.execute("PRAGMA application_id").fetchone()[0]
                conn.close()
                self.assertEqual(app_id, 0x47504B47)

                # 2. Google -> MBTiles 1.3 (.mbtiles)
                mb_path = tmp_path / "ge.mbtiles"
                mb_rep = client.download_geotiff(
                    aoi, 2, "2020-05-15", mb_path, pack="mbtiles"
                )
                self.assertTrue(mb_path.exists())
                self.assertGreater(mb_rep["total_tiles"], 0)
                conn = sqlite3.connect(str(mb_path))
                tile_cnt = conn.execute("SELECT COUNT(*) FROM tiles").fetchone()[0]
                conn.close()
                self.assertEqual(tile_cnt, mb_rep["total_tiles"])

                # 3. Google -> GeoTIFF with pure-Rust tiled overviews
                ov_path = tmp_path / "ge_overviews.tif"
                ov_rep = client.download_geotiff(
                    aoi, 3, "2020-05-15", ov_path, overviews=True
                )
                self.assertTrue(ov_path.exists())
                self.assertIn("cog", ov_rep)
                self.assertEqual(ov_rep["cog"]["backend"], "pure_rust_tiled_overviews")
                self.assertGreater(len(ov_rep["cog"]["overview_levels"]), 0)

    def test_wayback_and_all_sources_end_to_end(self) -> None:
        aoi = (10.0, 10.0, 40.0, 40.0)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            with self._make_client(tmp_path / "cache") as client:
                # query_point: wayback & all
                qp_wb = client.query_point(20.0, 20.0, 2, source="wayback")
                self.assertEqual(qp_wb["source"], "wayback")
                self.assertIn("2022-08-01", qp_wb["all_dates"])
                self.assertIn("2020-05-15", qp_wb["all_dates"])

                qp_all = client.query_point(20.0, 20.0, 2, source="all")
                self.assertEqual(qp_all["source"], "all")
                self.assertIn("google", qp_all)
                self.assertIn("wayback", qp_all)

                # query_availability: wayback & all
                av_wb = client.query_availability(aoi, 2, source="wayback")
                self.assertEqual(av_wb["source"], "wayback")
                self.assertGreaterEqual(len(av_wb["dates"]), 2)

                av_all = client.query_availability(aoi, 2, source="all")
                self.assertEqual(av_all["source"], "all")
                self.assertIn("google", av_all)
                self.assertIn("wayback", av_all)

                # query_catalog: wayback
                cat_wb = client.query_catalog(
                    [{"id": "wb_site", "aoi": aoi}], zoom=2, source="wayback"
                )
                self.assertEqual(cat_wb["source"], "esri_wayback")
                self.assertGreaterEqual(len(cat_wb["entries"]), 2)

                # download_geotiff: wayback -> EPSG:3857 GeoTIFF, GPKG, MBTiles
                wb_tif = tmp_path / "wayback.tif"
                wb_rep = client.download_geotiff(
                    aoi, 2, "2022-08-01", wb_tif, source="wayback", pack="tif"
                )
                self.assertTrue(wb_tif.exists())
                self.assertEqual(wb_rep["crs"], "EPSG:3857")
                self.assertEqual(wb_rep["release_num"], 200)

                wb_gpkg = tmp_path / "wayback.gpkg"
                wb_gpkg_rep = client.download_geotiff(
                    aoi, 2, "2022-08-01", wb_gpkg, source="wayback", pack="gpkg"
                )
                self.assertTrue(wb_gpkg.exists())
                self.assertGreater(wb_gpkg_rep["total_tiles"], 0)

                wb_mb = tmp_path / "wayback.mbtiles"
                wb_mb_rep = client.download_geotiff(
                    aoi, 2, "2022-08-01", wb_mb, source="wayback", pack="mbtiles"
                )
                self.assertTrue(wb_mb.exists())
                self.assertGreater(wb_mb_rep["total_tiles"], 0)

                # v1.1.0 Wayback alignment: jpeg_passthrough + stac_json + plan + read_array + dump_tiles
                wb_pt = tmp_path / "wayback_pt.tif"
                wb_pt_rep = client.download_geotiff(
                    aoi,
                    2,
                    "2022-08-01",
                    wb_pt,
                    source="wayback",
                    compression="jpeg_passthrough",
                    world_file=True,
                    provenance_json=True,
                    stac_json=True,
                )
                self.assertEqual(wb_pt_rep["effective_compression"], "jpeg_passthrough")
                self.assertTrue(wb_pt_rep["grid_snapped_to_tiles"])
                self.assertTrue(Path(wb_pt_rep["stac_path"]).is_file())
                stac_doc = json.loads(Path(wb_pt_rep["stac_path"]).read_text(encoding="utf-8"))
                self.assertEqual(stac_doc["stac_version"], "1.0.0")
                self.assertEqual(stac_doc["properties"]["proj:epsg"], 3857)

                wb_plan = client.plan(aoi, 2, "2022-08-01", source="wayback")
                self.assertEqual(wb_plan["source"], "wayback")
                self.assertEqual(wb_plan["crs"], "EPSG:3857")
                self.assertGreater(wb_plan["total_tiles"], 0)

                wb_arr, wb_meta = client.read_array(aoi, 2, "2022-08-01", source="wayback")
                self.assertEqual(wb_arr.ndim, 3)
                self.assertEqual(wb_arr.shape[2], 3)
                self.assertEqual(wb_meta["crs"], "EPSG:3857")

                wb_dump = tmp_path / "wb_dump"
                wb_dump_rep = client.dump_tiles(aoi, 2, "2022-08-01", wb_dump, source="wayback")
                self.assertGreater(wb_dump_rep["written_tiles"], 0)
                self.assertTrue((wb_dump / "manifest.json").is_file())

                # v1.1.0 latest_n rule + gehi.export_stac Collection export
                sel_tasks = client.compile_selection(
                    cat_wb,
                    rules=[{"kind": "latest_n", "n": 1, "min_coverage": 0.0}],
                    features=[{"id": "wb_site", "aoi": aoi}],
                    out_dir=tmp_path / "sel_out",
                )
                self.assertEqual(len(sel_tasks), 1)
                self.assertEqual(sel_tasks[0]["source"], "esri_wayback")

                stac_coll_dir = tmp_path / "stac_collection"
                coll_rep = gehi.export_stac(
                    [wb_pt_rep],
                    stac_coll_dir,
                    collection_id="py-test-coll",
                    overwrite=True,
                )
                self.assertEqual(coll_rep["item_count"], 1)
                self.assertTrue((stac_coll_dir / "collection.json").is_file())

    def test_mixed_dual_source_download_batch_and_resume(self) -> None:
        aoi = (10.0, 10.0, 40.0, 40.0)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            job_dir = tmp_path / "mixed_job"
            out_g1 = tmp_path / "g1.tif"
            out_wb = tmp_path / "wb1.tif"
            out_g2 = tmp_path / "g2.tif"
            mixed_tasks = [
                {
                    "id": "t-google-1",
                    "source": "google",
                    "aoi": aoi,
                    "zoom": 2,
                    "date": "2020-05-15",
                    "out_path": out_g1,
                },
                {
                    "id": "t-wayback-1",
                    "source": "wayback",
                    "aoi": aoi,
                    "zoom": 2,
                    "date": "2022-08-01",
                    "out_path": out_wb,
                },
                {
                    "id": "t-google-2",
                    "source": "google_earth",
                    "aoi": aoi,
                    "zoom": 2,
                    "date": "2018-06-15",
                    "out_path": out_g2,
                },
            ]

            with self._make_client(tmp_path / "cache") as client:
                res = client.download_batch(mixed_tasks, job_dir=job_dir, pack="tif")
                self.assertEqual(len(res), 3)
                # Verify exact input ordering and per-source CRS routing
                self.assertEqual([r["id"] for r in res], ["t-google-1", "t-wayback-1", "t-google-2"])
                self.assertEqual([r["source"] for r in res], ["google", "wayback", "google"])
                for r in res:
                    self.assertIsNone(r.get("error"), f"unexpected batch error: {r}")
                    self.assertTrue(Path(r["out_path"]).is_file())
                    self.assertIsNotNone(r.get("report"))
                self.assertEqual(res[0]["report"]["crs"], "EPSG:4326")
                self.assertEqual(res[1]["report"]["crs"], "EPSG:3857")
                self.assertEqual(res[1]["report"]["release_num"], 200)
                self.assertEqual(res[2]["report"]["crs"], "EPSG:4326")

                # Combined STAC export works across Google + Wayback reports from the same batch
                stac_dir = tmp_path / "mixed_stac"
                stac_rep = gehi.export_stac(
                    [r["report"] for r in res],
                    stac_dir,
                    collection_id="mixed-batch",
                    overwrite=True,
                )
                self.assertEqual(stac_rep["item_count"], 3)
                self.assertTrue((stac_dir / "collection.json").is_file())

                # Second call with resume=True skips all 3 tasks idempotently with 0 new tile requests
                ge_before = sum(self.ge_server.request_counts.values())
                wb_before = sum(self.wb_server.request_counts.values())
                resumed = client.download_batch(
                    mixed_tasks, job_dir=job_dir, pack="tif", resume=True
                )
                self.assertEqual(len(resumed), 3)
                self.assertEqual(
                    [r["id"] for r in resumed], ["t-google-1", "t-wayback-1", "t-google-2"]
                )
                for r in resumed:
                    self.assertIsNone(r.get("error"))
                self.assertEqual(sum(self.ge_server.request_counts.values()), ge_before)
                self.assertEqual(sum(self.wb_server.request_counts.values()), wb_before)


class TestExamplesContract(unittest.TestCase):
    def test_examples_compile_and_match_client_signatures(self):
        import ast
        import inspect

        examples_dir = Path(__file__).resolve().parents[2] / "examples"
        py_files = sorted(examples_dir.glob("*.py"))
        self.assertGreaterEqual(len(py_files), 2)

        client_sigs = {}
        for name in dir(gehi.Client):
            if name.startswith("_"):
                continue
            attr = getattr(gehi.Client, name)
            try:
                client_sigs[name] = inspect.signature(attr)
            except (TypeError, ValueError):
                pass

        for script in py_files:
            src = script.read_text(encoding="utf-8")
            tree = ast.parse(src, filename=str(script))
            compile(tree, str(script), "exec")

            for node in ast.walk(tree):
                if (
                    isinstance(node, ast.Call)
                    and isinstance(node.func, ast.Attribute)
                    and isinstance(node.func.value, ast.Name)
                    and node.func.value.id == "client"
                    and node.func.attr in client_sigs
                ):
                    sig = client_sigs[node.func.attr]
                    valid_params = set(sig.parameters.keys()) - {"self"}
                    for kw in node.keywords:
                        if kw.arg is not None:
                            self.assertIn(
                                kw.arg,
                                valid_params,
                                f"{script.name}: client.{node.func.attr}() uses unknown kwarg '{kw.arg}'",
                            )


if __name__ == "__main__":
    unittest.main()
