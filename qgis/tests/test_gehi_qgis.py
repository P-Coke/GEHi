"""Automated verification suite for the GEHi Phase 2A / 2A.1 QGIS plugin.

Designed to run inside QGIS 3.44's bundled Python (`python-qgis.bat`) with real PyQt + PyQGIS.
"""

from __future__ import annotations

import ast
import configparser
import json
import os
import re
import sys
import unittest
from pathlib import Path
from urllib.parse import unquote

REPO_ROOT = Path(__file__).resolve().parents[2]
QGIS_DIR = REPO_ROOT / "qgis"
PLUGIN_DIR = QGIS_DIR / "gehi_qgis"

if str(QGIS_DIR) not in sys.path:
    sys.path.insert(0, str(QGIS_DIR))

from gehi_qgis import compat, i18n  # noqa: E402
from gehi_qgis.core.api_client import GehiApiClient  # noqa: E402
from gehi_qgis.core.layer_controller import (  # noqa: E402
    build_layer_uri,
    build_wmts_layer_uri,
    build_xyz_layer_uri,
    should_refresh_dates,
    transform_bounds_4326_to_crs,
    transform_center_4326_to_crs,
)
from gehi_qgis.core.server_manager import (  # noqa: E402
    ServerManager,
    discover_gehi_binary,
    parse_handshake_line,
)
from gehi_qgis.core.state import (  # noqa: E402
    ZOOM_LOCK_MAX_DELTA,
    DateEntry,
    IdentifyResult,
    LayerSpec,
    PluginState,
    PointDatesResult,
    ServerInfo,
    compute_effective_lock_zoom,
    format_gsd,
    gsd_meters_at_lat,
    resolution_to_xyz_zoom,
)
from gehi_qgis.plugin import GehiPlugin  # noqa: E402
from gehi_qgis.ui.identify_dock import (  # noqa: E402
    IdentifyDock,
    format_tile_metadata_clipboard,
)
from gehi_qgis.ui.timeline_hud import (  # noqa: E402
    TimelineHud,
    compute_dial_window,
    compute_edge_follow_window,
    compute_floating_hud_width,
    compute_tick_positions,
    filter_date_entries,
    group_entries_by_year,
    group_entries_by_year_span,
    step_dial_window_mode,
)
from qgis.core import (  # noqa: E402
    QgsApplication,
    QgsCoordinateReferenceSystem,
    QgsProject,
    QgsRasterLayer,
)
from qgis.PyQt.QtCore import QCoreApplication, QEventLoop, QSettings, QTimer  # noqa: E402
from qgis.PyQt.QtGui import QColor, QPalette  # noqa: E402
from qgis.PyQt.QtWidgets import QMainWindow, QWidget  # noqa: E402

_QGS_APP: QgsApplication | None = None


def setUpModule() -> None:  # noqa: N802
    global _QGS_APP
    os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
    if QgsApplication.instance() is None:
        _QGS_APP = QgsApplication([], True)
        _QGS_APP.initQgis()


def tearDownModule() -> None:  # noqa: N802
    global _QGS_APP
    if _QGS_APP is not None:
        _QGS_APP.exitQgis()
        _QGS_APP = None


# Regex detecting PyQt5-only bare enum leaks outside compat.py
_BARE_PYQT5_ENUM_PATTERNS = [
    re.compile(
        r"\bQt\.(Horizontal|Vertical|Align\w+|Key_\w+|LeftButton|RightButton|NoFocus|ClickFocus|StrongFocus|ToolButton\w+|WA_\w+|ArrowCursor|CrossCursor|PointingHandCursor|OpenHandCursor|ClosedHandCursor|SolidLine|NoPen|SolidPattern|NoBrush|UserRole|DisplayRole|CustomContextMenu|RightArrow|DownArrow|NoArrow|AltModifier|ControlModifier|ShiftModifier|KeepAspectRatio|SmoothTransformation|ScrollBar\w+)\b"
    ),
    re.compile(r"\bQPalette\.(Window|WindowText|Base|Text|Button|Mid|Highlight|HighlightedText)\b"),
    re.compile(r"\bQEvent\.(Resize|Enter|Leave|PaletteChange|ApplicationPaletteChange|Show)\b"),
    re.compile(r"\bQSizePolicy\.(Fixed|Preferred|Expanding|Minimum|Maximum)\b"),
    re.compile(r"\bQToolButton\.(InstantPopup|MenuButtonPopup)\b"),
    re.compile(r"\bQFrame\.(NoFrame|StyledPanel|HLine|VLine)\b"),
    re.compile(r"\bQPainter\.(Antialiasing|SmoothPixmapTransform)\b"),
    re.compile(r"\bQNetworkReply\.(NoError|OperationCanceledError)\b"),
    re.compile(r"\bQProcess\.(NotRunning|Starting|Running|SeparateChannels)\b"),
    re.compile(r"\bQComboBox\.AdjustToContents\b"),
    re.compile(r"\bQAbstractItemView\.(SingleSelection|SelectRows|NoEditTriggers)\b"),
    re.compile(r"\bQHeaderView\.(Interactive|Stretch|ResizeToContents)\b"),
    re.compile(r"\bQEasingCurve\.(OutCubic|Linear)\b"),
]

_FORBIDDEN_IMPORTS = {"requests", "PIL", "Pillow", "numpy", "httpx", "urllib3", "aiohttp"}

# Emoji & decorative UI symbol ranges forbidden in plugin code/translations
_FORBIDDEN_SYMBOL_RE = re.compile(
    "["
    "\U0001F300-\U0001FAFF"  # emojis / pictographs
    "\u2600-\u27BF"  # dingbats & misc symbols (gear, check, warn, etc.)
    "\u25B6\u25C0\u25B8\u25BE\u25C2\u25B4"  # triangle arrows
    "\u00D7"  # multiplication sign used as close glyph
    "]"
)


class _DummyCanvas(QWidget):
    """Minimal Qt canvas widget exposing `viewport()` for real HUD dock/float tests."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._vp = QWidget(self)
        self._vp.resize(1200, 720)
        self.resize(1200, 720)

    def viewport(self) -> QWidget:
        return self._vp


class _DummyIface:
    def __init__(self, main_window: QMainWindow, canvas: _DummyCanvas) -> None:
        self._mw = main_window
        self._canvas = canvas

    def mainWindow(self) -> QMainWindow:  # noqa: N802
        return self._mw

    def mapCanvas(self) -> _DummyCanvas:  # noqa: N802
        return self._canvas


class TestStaticHygieneAndContracts(unittest.TestCase):
    def test_metadata_txt_declares_qgis_340_and_qt6(self) -> None:
        meta_path = PLUGIN_DIR / "metadata.txt"
        self.assertTrue(meta_path.is_file())
        cp = configparser.ConfigParser()
        cp.read(meta_path, encoding="utf-8")
        gen = cp["general"]
        self.assertEqual(gen["qgisMinimumVersion"], "3.40")
        self.assertEqual(gen["supportsQt6"], "True")
        icon_rel = gen["icon"]
        self.assertTrue((PLUGIN_DIR / icon_rel).is_file(), f"Missing icon: {icon_rel}")

    def test_zero_third_party_imports_and_zero_bare_pyqt5_enums(self) -> None:
        py_files = sorted(PLUGIN_DIR.rglob("*.py"))
        self.assertGreaterEqual(len(py_files), 10)
        for py_file in py_files:
            src = py_file.read_text(encoding="utf-8")
            tree = ast.parse(src, filename=str(py_file))
            for node in ast.walk(tree):
                if isinstance(node, ast.Import):
                    for alias in node.names:
                        top = alias.name.split(".")[0]
                        self.assertNotIn(
                            top, _FORBIDDEN_IMPORTS, f"Forbidden import {top} in {py_file}"
                        )
                elif isinstance(node, ast.ImportFrom) and node.module:
                    top = node.module.split(".")[0]
                    self.assertNotIn(
                        top, _FORBIDDEN_IMPORTS, f"Forbidden import {top} in {py_file}"
                    )

            if py_file.name != "compat.py":
                for pat in _BARE_PYQT5_ENUM_PATTERNS:
                    m = pat.search(src)
                    self.assertIsNone(
                        m,
                        f"Bare PyQt5 enum '{m.group(0) if m else ''}' leaked in {py_file}; route through compat.py",
                    )

    def test_zero_emoji_or_decorative_symbols_in_ui_and_i18n(self) -> None:
        for path in list(PLUGIN_DIR.rglob("*.py")) + list((PLUGIN_DIR / "i18n").glob("*.json")):
            text = path.read_text(encoding="utf-8")
            m = _FORBIDDEN_SYMBOL_RE.search(text)
            self.assertIsNone(
                m,
                f"Forbidden emoji/decorative symbol {repr(m.group(0)) if m else ''} found in {path}",
            )

    def test_i18n_zh_cn_covers_all_tr_calls_and_placeholders(self) -> None:
        zh_path = PLUGIN_DIR / "i18n" / "zh_CN.json"
        zh_catalog: dict[str, str] = json.loads(zh_path.read_text(encoding="utf-8"))

        keys_used: set[str] = set()
        for py_file in PLUGIN_DIR.rglob("*.py"):
            tree = ast.parse(py_file.read_text(encoding="utf-8"), filename=str(py_file))
            for node in ast.walk(tree):
                if (
                    isinstance(node, ast.Call)
                    and isinstance(node.func, ast.Name)
                    and node.func.id == "tr"
                    and node.args
                    and isinstance(node.args[0], ast.Constant)
                    and isinstance(node.args[0].value, str)
                ):
                    keys_used.add(node.args[0].value)

        self.assertGreaterEqual(len(keys_used), 60)
        missing = sorted(k for k in keys_used if k not in zh_catalog)
        self.assertEqual(missing, [], f"Missing zh_CN translations for keys: {missing}")

        placeholder_re = re.compile(r"\{([a-zA-Z_][a-zA-Z0-9_]*)\}")
        for k, v in zh_catalog.items():
            self.assertEqual(
                set(placeholder_re.findall(k)),
                set(placeholder_re.findall(v)),
                f"Placeholder mismatch for i18n key: {k!r} -> {v!r}",
            )

        # Runtime switching check
        i18n.refresh_locale("zh_CN")
        self.assertEqual(i18n.tr("GEHi Historical Imagery"), "GEHi 历史影像")
        self.assertEqual(i18n.tr("{year} ({count})", year="2024", count=8), "2024 (8期)")
        i18n.refresh_locale("en")
        self.assertEqual(i18n.tr("GEHi Historical Imagery"), "GEHi Historical Imagery")


class TestCompatPaletteAndCoreLogic(unittest.TestCase):
    def test_palette_derivation_light_and_dark_and_svg_icons(self) -> None:
        light_pal = QPalette()
        light_pal.setColor(compat.PaletteRole.Window, QColor(242, 242, 242))
        light_pal.setColor(compat.PaletteRole.WindowText, QColor(28, 28, 28))
        self.assertFalse(compat.is_dark_palette(light_pal))
        light_colors = compat.derive_hud_colors(light_pal)
        self.assertGreater(light_colors["surface"].red(), 200)

        dark_pal = QPalette()
        dark_pal.setColor(compat.PaletteRole.Window, QColor(38, 41, 46))
        dark_pal.setColor(compat.PaletteRole.WindowText, QColor(232, 234, 237))
        self.assertTrue(compat.is_dark_palette(dark_pal))
        dark_colors = compat.derive_hud_colors(dark_pal)
        self.assertLess(dark_colors["surface"].red(), 80)

        for svg in (
            "gehi_main.svg",
            "gehi_zoom_lock.svg",
            "gehi_snapshot.svg",
            "gehi_pin.svg",
            "gehi_identify.svg",
            "gehi_prev.svg",
            "gehi_next.svg",
            "gehi_close.svg",
            "gehi_menu.svg",
        ):
            icon = compat.load_icon(svg)
            self.assertFalse(icon.isNull(), f"Bundled SVG failed to load: {svg}")

    def test_zoom_lock_guardrail_delta2_and_gsd_math(self) -> None:
        self.assertEqual(ZOOM_LOCK_MAX_DELTA, 2)
        self.assertEqual(resolution_to_xyz_zoom(156543.03392804097), 0)
        self.assertEqual(resolution_to_xyz_zoom(156543.03392804097 / (2**16)), 16)
        self.assertEqual(resolution_to_xyz_zoom(156543.03392804097 / (2**18)), 18)

        # Within delta <= 2 -> active
        self.assertEqual(compute_effective_lock_zoom(18, 18), (18, False))
        self.assertEqual(compute_effective_lock_zoom(18, 16), (18, False))
        # Zoomed out past delta > 2 -> paused cleanly
        self.assertEqual(compute_effective_lock_zoom(18, 15), (None, True))
        self.assertEqual(compute_effective_lock_zoom(18, 8), (None, True))
        # Unlocked
        self.assertEqual(compute_effective_lock_zoom(None, 10), (None, False))

        # Latitude-corrected GSD calculation & formatting
        eq_z17 = gsd_meters_at_lat(0.0, 17)
        lat60_z17 = gsd_meters_at_lat(60.0, 17)
        self.assertAlmostEqual(eq_z17, 1.1943, places=3)
        self.assertAlmostEqual(lat60_z17, eq_z17 * 0.5, places=4)
        self.assertEqual(format_gsd(152.4), "152 m/px")
        self.assertEqual(format_gsd(12.34), "12.3 m/px")
        self.assertEqual(format_gsd(1.194), "1.19 m/px")
        self.assertEqual(format_gsd(0.597), "60 cm/px")
        self.assertEqual(format_gsd(0.075), "7.5 cm/px")

    def test_precision_dial_3_segment_window_filtering_and_year_grouping(self) -> None:
        # Plan A edge-follow window: free cursor in middle 70%, smooth follow near 15% edges
        # Window [5, 15] (span 10, margin 1.5 -> free zone [6.5, 13.5])
        ws, we, cf = compute_edge_follow_window(10.0, 5.0, 0.0, 30.0, 10.0, edge_margin=0.15)
        self.assertAlmostEqual(ws, 5.0)
        self.assertAlmostEqual(we, 15.0)
        self.assertAlmostEqual(cf, 0.5)

        # Dragging right past 85% (t=14.5 > 13.5) shifts window rightward smoothly
        ws, we, cf = compute_edge_follow_window(14.5, 5.0, 0.0, 30.0, 10.0, edge_margin=0.15)
        self.assertAlmostEqual(ws, 6.0)
        self.assertAlmostEqual(we, 16.0)
        self.assertAlmostEqual(cf, 0.85)

        # Dragging left past 15% (t=5.5 < 6.5) shifts window leftward smoothly
        ws, we, cf = compute_edge_follow_window(5.5, 5.0, 0.0, 30.0, 10.0, edge_margin=0.15)
        self.assertAlmostEqual(ws, 4.0)
        self.assertAlmostEqual(we, 14.0)
        self.assertAlmostEqual(cf, 0.15)

        # Clamps cleanly at total_min / total_max
        ws, we, cf = compute_edge_follow_window(0.0, 5.0, 0.0, 30.0, 10.0, edge_margin=0.15)
        self.assertAlmostEqual(ws, 0.0)
        self.assertAlmostEqual(cf, 0.0)

        # Ctrl + Wheel density stepping
        self.assertEqual(step_dial_window_mode("count:11", zoom_in=True), "count:7")
        self.assertEqual(step_dial_window_mode("count:7", zoom_in=True), "count:7")
        self.assertEqual(step_dial_window_mode("count:11", zoom_in=False), "count:17")
        self.assertEqual(step_dial_window_mode("span:all", zoom_in=False), "span:all")

        # Wide floating HUD width bounds (~62% clamped to 860..1120 and viewport - 24)
        self.assertEqual(compute_floating_hud_width(1920), 1120)
        self.assertEqual(compute_floating_hud_width(1500), 930)
        self.assertEqual(compute_floating_hud_width(1200), 860)
        self.assertEqual(compute_floating_hud_width(900), 860)
        self.assertEqual(compute_floating_hud_width(1920, saved_width=980), 980)

        # Centered 3-segment window helper (used on initial centering / global bar jump)
        ws, we, cf = compute_dial_window(10.0, 0.0, 20.0, 6.0)
        self.assertAlmostEqual(ws, 7.0)
        self.assertAlmostEqual(we, 13.0)
        self.assertAlmostEqual(cf, 0.5)

        # Coverage + year filtering
        entries = [
            DateEntry("2018-04-10", "google", 0.25),
            DateEntry("2020-06-15", "google", 0.55),
            DateEntry("2022-03-01", "google", 0.85),
            DateEntry("2024-01-12", "google", 0.40),
            DateEntry("2024-08-20", "google", 0.95),
        ]
        filtered = filter_date_entries(entries, min_coverage_pct=70, year_min=2020, year_max=2024)
        self.assertEqual([e.date for e in filtered], ["2022-03-01", "2024-08-20"])

        # Descending 5-year bucket grouping & 1-year grouping
        grouped_5y = group_entries_by_year_span(entries, span_years=5)
        self.assertEqual([b for b, _ in grouped_5y], ["2020-2024", "2015-2019"])
        self.assertEqual(
            [e.date for e in grouped_5y[0][1]],
            ["2024-08-20", "2024-01-12", "2022-03-01", "2020-06-15"],
        )
        self.assertEqual([e.date for e in grouped_5y[1][1]], ["2018-04-10"])

        grouped = group_entries_by_year(entries)
        self.assertEqual([yr for yr, _ in grouped], ["2024", "2022", "2020", "2018"])
        self.assertEqual([e.date for e in grouped[0][1]], ["2024-08-20", "2024-01-12"])

    def test_layer_spec_qgz_roundtrip_uri_builders_and_crs_transforms(self) -> None:
        spec = LayerSpec(
            source="google",
            date="2024-03-18",
            render_mode="wmts512",
            policy="on_or_before",
            fallback=6,
            lock_zoom=17,
            default_fallback=True,
            quality=90,
            is_snapshot=True,
            display_date="2024-03-18",
        )
        raw = spec.to_json()
        parsed = LayerSpec.from_json(raw)
        self.assertEqual(parsed, spec)
        self.assertIsNone(LayerSpec.from_json("not-json"))

        srv = ServerInfo(
            url="http://127.0.0.1:54321",
            host="127.0.0.1",
            port=54321,
            token="abc123token",
            api_version=1,
            gehi_version="1.1.0",
            pid=999,
        )
        wmts_uri = build_wmts_layer_uri(srv, spec)
        self.assertIn("layers=gehi_512", wmts_uri)
        self.assertIn("tileMatrixSet=GoogleMapsCompatible512", wmts_uri)
        self.assertIn("crs=EPSG:3857", wmts_uri)
        decoded_wmts = unquote(wmts_uri)
        self.assertIn(
            "http://127.0.0.1:54321/wmts/google/2024-03-18/WMTSCapabilities.xml?",
            decoded_wmts,
        )
        self.assertIn("lock_zoom=17", decoded_wmts)
        self.assertIn("token=abc123token", decoded_wmts)

        xyz_spec = LayerSpec(source="wayback", date="r64776", render_mode="xyz256")
        xyz_uri = build_layer_uri(srv, xyz_spec)
        self.assertTrue(xyz_uri.startswith("type=xyz&url="))
        decoded_xyz = unquote(xyz_uri)
        self.assertIn("/tiles/wayback/r64776/{z}/{x}/{y}.auto?tile_size=256", decoded_xyz)
        self.assertIn("token=abc123token", decoded_xyz)

        self.assertTrue(should_refresh_dates(None, None, (0.0, 0.0, 1.0, 1.0), 12))
        self.assertFalse(
            should_refresh_dates((0.0, 0.0, 1.0, 1.0), 12, (0.05, 0.05, 1.05, 1.05), 12)
        )
        self.assertTrue(should_refresh_dates((0.0, 0.0, 1.0, 1.0), 12, (0.4, 0.0, 1.4, 1.0), 12))

        # Zoom/Pan to Tile CRS coordinate transformation (EPSG:4326 -> EPSG:3857 with 10% pad)
        merc = QgsCoordinateReferenceSystem("EPSG:3857")
        ctx = QgsProject.instance().transformContext()
        bounds = (116.38, 39.90, 116.40, 39.92)
        rect_unpadded = transform_bounds_4326_to_crs(bounds, merc, ctx, pad_ratio=0.0)
        rect_padded = transform_bounds_4326_to_crs(bounds, merc, ctx, pad_ratio=0.10)
        self.assertIsNotNone(rect_unpadded)
        self.assertIsNotNone(rect_padded)
        assert rect_unpadded is not None and rect_padded is not None
        self.assertAlmostEqual(rect_padded.width(), rect_unpadded.width() * 1.2, delta=5.0)
        self.assertAlmostEqual(rect_padded.height(), rect_unpadded.height() * 1.2, delta=5.0)

        center_3857 = transform_center_4326_to_crs(bounds, merc, ctx)
        self.assertIsNotNone(center_3857)
        assert center_3857 is not None
        self.assertAlmostEqual(center_3857.x(), rect_unpadded.center().x(), delta=10.0)
        self.assertAlmostEqual(center_3857.y(), rect_unpadded.center().y(), delta=10.0)

    def test_handshake_parser_tick_positions_and_point_dates_model(self) -> None:
        line = '{"status":"ready","url":"http://127.0.0.1:49152","host":"127.0.0.1","port":49152,"token":"deadbeef","api_version":1,"gehi_version":"1.1.0","pid":1234}'
        info = parse_handshake_line(line)
        self.assertIsNotNone(info)
        assert info is not None
        self.assertEqual(info.port, 49152)
        self.assertEqual(info.token, "deadbeef")
        self.assertIsNone(parse_handshake_line("warning: something"))
        self.assertIsNone(parse_handshake_line('{"status":"error"}'))

        entries = [
            DateEntry(date="2015-01-01", source="google", coverage_ratio=0.5),
            DateEntry(date="2020-01-01", source="google", coverage_ratio=0.95),
            DateEntry(date="2025-01-01", source="google", coverage_ratio=1.0),
        ]
        pos = compute_tick_positions(entries, 10.0, 210.0)
        self.assertEqual(len(pos), 3)
        self.assertAlmostEqual(pos[0], 10.0, places=2)
        self.assertAlmostEqual(pos[2], 210.0, places=2)
        self.assertTrue(100.0 < pos[1] < 120.0)

        pd = PointDatesResult.from_api_dict(
            {
                "ok": True,
                "source": "google",
                "lon": 116.39,
                "lat": 39.91,
                "min_zoom": 15,
                "max_zoom": 17,
                "all_dates": ["2020-05-01", "2024-03-18"],
                "per_zoom": [
                    {
                        "zoom": 15,
                        "gsd_m": 3.66,
                        "tile_id": "301",
                        "got_tile_id": "301",
                        "is_fallback": False,
                        "tile_bounds": {
                            "west": 116.3,
                            "south": 39.8,
                            "east": 116.4,
                            "north": 39.9,
                        },
                        "date_count": 1,
                        "dates": ["2020-05-01"],
                        "dated_tiles": [{"date": "2020-05-01", "epoch": 12}],
                    },
                    {
                        "zoom": 17,
                        "gsd_m": 0.916,
                        "tile_id": "30123",
                        "got_tile_id": "30123",
                        "is_fallback": False,
                        "tile_bounds": {
                            "west": 116.38,
                            "south": 39.90,
                            "east": 116.40,
                            "north": 39.92,
                        },
                        "date_count": 2,
                        "dates": ["2020-05-01", "2024-03-18"],
                        "dated_tiles": [
                            {"date": "2020-05-01", "epoch": 12},
                            {"date": "2024-03-18", "epoch": 42, "copyright": "Maxar"},
                        ],
                    },
                    {
                        "zoom": 16,
                        "gsd_m": 1.83,
                        "tile_id": "3012",
                        "got_tile_id": None,
                        "is_fallback": True,
                        "tile_bounds": {
                            "west": 116.35,
                            "south": 39.85,
                            "east": 116.40,
                            "north": 39.92,
                        },
                        "date_count": 0,
                        "dates": [],
                        "dated_tiles": [],
                    },
                ],
            }
        )
        self.assertEqual([r.zoom for r in pd.per_zoom], [17, 16, 15])
        self.assertTrue(pd.per_zoom[0].has_native_data)
        self.assertFalse(pd.per_zoom[1].has_native_data)
        clip = json.loads(format_tile_metadata_clipboard(pd.per_zoom[0], "google"))
        self.assertEqual(clip["tile_id"], "30123")
        self.assertIn("POLYGON((", clip["wkt"])


class TestHudDockLifecycleAndLiveServer(unittest.TestCase):
    def test_hud_dock_close_reopen_float_lifecycle_regression(self) -> None:
        """Regression test: float -> dock -> close -> reopen -> float -> dock with DeferredDelete flush."""
        settings = QSettings()
        old_docked = settings.value("gehi/hud_docked", None)
        settings.setValue("gehi/hud_docked", False)

        def _flush_qt() -> None:
            # Flush BOTH normal events and DeferredDelete (catches ~QWidgetAction deleting hud!)
            QCoreApplication.sendPostedEvents(None, compat.EventType.DeferredDelete)
            QCoreApplication.processEvents()
            loop = QEventLoop()
            QTimer.singleShot(0, loop.quit)
            loop.exec_()
            QCoreApplication.sendPostedEvents(None, compat.EventType.DeferredDelete)

        mw = QMainWindow()
        canvas = _DummyCanvas(mw)
        mw.setCentralWidget(canvas)
        mw.resize(1200, 760)
        mw.show()

        plugin = GehiPlugin(_DummyIface(mw, canvas))
        try:
            # 1. Start floating
            plugin._show_hud()
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            assert plugin.hud is not None
            self.assertFalse(plugin.hud.is_docked)
            self.assertTrue(plugin.hud.isVisible())

            # 2. Pin (dock to top toolbar)
            plugin._set_hud_docked(True)
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            self.assertTrue(plugin.hud.is_docked)
            self.assertIsNotNone(plugin.dock_toolbar)
            self.assertIsNotNone(plugin._dock_host)
            assert plugin.dock_toolbar is not None
            self.assertTrue(plugin.dock_toolbar.isVisible())
            self.assertTrue(plugin.hud.isVisible())

            # 3. Close while docked
            plugin._hide_hud_only()
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            self.assertFalse(plugin.hud.isVisible())
            self.assertFalse(plugin.dock_toolbar.isVisible())

            # 4. Reopen while docked
            plugin._show_hud()
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            self.assertTrue(plugin.hud.is_docked)
            self.assertTrue(plugin.dock_toolbar.isVisible())
            self.assertTrue(plugin.hud.isVisible())

            # 5. Unpin back to floating over canvas viewport (previously triggered ~QWidgetAction -> deleted hud!)
            plugin._set_hud_docked(False)
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            self.assertFalse(plugin.hud.is_docked)
            self.assertFalse(plugin.dock_toolbar.isVisible())
            self.assertIs(plugin.hud.parent(), canvas.viewport())
            self.assertTrue(plugin.hud.isVisible())

            # 6. Close while floating after unpin (exact crash sequence reported in QGIS 3.44!)
            plugin._hide_hud_only()
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            self.assertFalse(plugin.hud.isVisible())

            # 7. Reopen floating, dock again, close, reopen
            plugin._show_hud()
            _flush_qt()
            self.assertTrue(plugin.hud.isVisible())
            plugin._set_hud_docked(True)
            _flush_qt()
            self.assertTrue(plugin.hud.isVisible())
            self.assertTrue(plugin.dock_toolbar.isVisible())
            plugin._hide_hud_only()
            _flush_qt()
            plugin._show_hud()
            _flush_qt()
            self.assertTrue(compat.is_qt_alive(plugin.hud))
            self.assertTrue(plugin.hud.isVisible())
        finally:
            if compat.is_qt_alive(plugin.hud):
                assert plugin.hud is not None
                if compat.is_qt_alive(plugin._dock_host_layout):
                    assert plugin._dock_host_layout is not None
                    plugin._dock_host_layout.removeWidget(plugin.hud)
                plugin.hud.cleanup()
                plugin.hud.setParent(None)
                plugin.hud.deleteLater()
            if compat.is_qt_alive(plugin.dock_toolbar):
                assert plugin.dock_toolbar is not None
                mw.removeToolBar(plugin.dock_toolbar)
                plugin.dock_toolbar.deleteLater()
            mw.close()
            mw.deleteLater()
            _flush_qt()
            if old_docked is None:
                settings.remove("gehi/hud_docked")
            else:
                settings.setValue("gehi/hud_docked", old_docked)

    def test_live_server_manager_wmts_512_qgs_raster_layer_and_widgets(self) -> None:
        binary = discover_gehi_binary(plugin_dir=PLUGIN_DIR, repo_root=REPO_ROOT)
        self.assertIsNotNone(binary, "Expected target/release-cli/gehi.exe to be discovered")

        mgr = ServerManager()
        ready_box: list[ServerInfo] = []
        err_box: list[str] = []
        loop = QEventLoop()

        def _on_ready(info: ServerInfo) -> None:
            ready_box.append(info)
            loop.quit()

        def _on_err(msg: str) -> None:
            err_box.append(msg)
            loop.quit()

        mgr.serverReady.connect(_on_ready)
        mgr.serverError.connect(_on_err)
        QTimer.singleShot(8000, loop.quit)

        try:
            started = mgr.ensure_started()
            self.assertTrue(started)
            loop.exec_()

            self.assertEqual(err_box, [], f"ServerManager error: {err_box}")
            self.assertEqual(len(ready_box), 1, "Expected ServerInfo handshake from gehi serve")
            info = ready_box[0]
            self.assertGreater(info.port, 0)
            self.assertIsNotNone(info.token)

            # 1. Verify QNetworkAccessManager GehiApiClient against live /api/metrics
            api = GehiApiClient()
            api.set_server(info)
            metrics_box: list[dict] = []
            m_loop = QEventLoop()
            api.metricsReady.connect(lambda d: (metrics_box.append(d), m_loop.quit()))
            QTimer.singleShot(5000, m_loop.quit)
            api.fetch_metrics()
            m_loop.exec_()
            self.assertEqual(len(metrics_box), 1)
            self.assertTrue(metrics_box[0].get("ok"))

            # 2. Verify REAL QGIS 3.44 QgsRasterLayer loads our WMTS 512px capabilities cleanly
            spec = LayerSpec(source="google", date="latest", render_mode="wmts512")
            wmts_uri = build_wmts_layer_uri(info, spec)
            layer = QgsRasterLayer(wmts_uri, "GEHi WMTS 512 Test", "wms")
            self.assertTrue(
                layer.isValid(),
                f"QGIS 3.44 failed to validate WMTS 512px layer: {layer.error().message()}",
            )

            # 3. Verify XYZ 256px QgsRasterLayer also validates cleanly
            xyz_uri = build_xyz_layer_uri(
                info, LayerSpec(source="google", date="latest", render_mode="xyz256")
            )
            xyz_layer = QgsRasterLayer(xyz_uri, "GEHi XYZ 256 Test", "wms")
            self.assertTrue(xyz_layer.isValid())

            # 4. Instantiate TimelineHud (Plan A forward dial + wide anti-jitter layout) & IdentifyDock
            state = PluginState()
            state.set_server_state("running", info.url, info)
            state.set_canvas_center_lat(39.91)
            hud = TimelineHud(state, canvas=None)

            # Verify QGraphicsOpacityEffect is completely removed (runtime & AST) and track >= 360px
            self.assertIsNone(hud.graphicsEffect())
            self.assertGreaterEqual(hud.dial.minimumWidth(), 360)
            hud_tree = ast.parse(
                (PLUGIN_DIR / "ui" / "timeline_hud.py").read_text(encoding="utf-8")
            )
            imported_names = {
                alias.name
                for node in ast.walk(hud_tree)
                if isinstance(node, (ast.Import, ast.ImportFrom))
                for alias in node.names
            }
            self.assertNotIn("QGraphicsOpacityEffect", imported_names)

            # Verify anti-jitter fixed control widths remain stable across date/lock changes
            date_btn_w_before = hud._date_btn.width()
            lock_btn_w_before = hud._lock_btn.width()
            state.set_dates(
                [
                    DateEntry("2020-05-01", "google", 0.55),
                    DateEntry("2024-01-10", "google", 0.72),
                    DateEntry("2024-03-18", "google", 0.96),
                ]
            )
            state.set_date("2024-03-18", "2024-03-18")
            self.assertEqual(hud._date_btn.width(), date_btn_w_before)

            # Verify forward scrub: dragging rightward moves toward newer dates
            hud.dial.resize(400, 40)
            hud.dial._apply_forward_scrub(30.0, from_global_bar=False)
            left_idx = hud.dial.selected_index()
            hud.dial._apply_forward_scrub(370.0, from_global_bar=False)
            right_idx = hud.dial.selected_index()
            self.assertGreater(right_idx, left_idx)

            # Verify 5-year grouped date menu: multi-entry bucket -> submenu, 1-entry bucket -> direct item
            state.set_dates(
                [
                    DateEntry("2018-06-01", "google", 0.60),
                    DateEntry("2020-05-01", "google", 0.55),
                    DateEntry("2024-01-10", "google", 0.72),
                    DateEntry("2024-03-18", "google", 0.96),
                ]
            )
            state.set_date("2024-03-18", "2024-03-18")
            submenu_titles = [
                act.text() for act in hud._date_menu.actions() if act.menu() is not None
            ]
            direct_texts = [
                act.text()
                for act in hud._date_menu.actions()
                if act.menu() is None and not act.isSeparator()
            ]
            self.assertEqual(len(submenu_titles), 1)
            self.assertIn("2020-2024", submenu_titles[0])
            self.assertTrue(any("2018-06-01" in t for t in direct_texts))

            # Verify delta <= 2 guardrail, GSD tooltip, and fixed lock width
            state.set_locked_zoom(18)
            state.set_canvas_zoom(16)
            self.assertFalse(state.lock_suspended)
            self.assertEqual(hud._lock_btn.text(), "Z18")
            self.assertEqual(hud._lock_btn.width(), lock_btn_w_before)
            self.assertIn("cm/px", hud._lock_btn.toolTip())

            state.set_canvas_zoom(15)
            self.assertTrue(state.lock_suspended)
            self.assertEqual(hud._lock_btn.text(), "Z18*")
            self.assertEqual(hud._lock_btn.width(), lock_btn_w_before)

            dock = IdentifyDock()
            dock.set_result(
                IdentifyResult(
                    source="google",
                    lon=116.39,
                    lat=39.91,
                    requested_zoom=17,
                    effective_zoom=17,
                    target_date="2024-03-18",
                    match_policy="on_or_before",
                    found=True,
                    target_tile_id="30123",
                    got_tile_id="30123",
                    got_level=17,
                    is_fallback_zoom=False,
                    fallback_depth=0,
                    is_default_layer=False,
                    actual_date="2024-03-18",
                    date_diff_days=0,
                    epoch=42,
                    provider_id=101,
                    copyright="Maxar Technologies",
                    release_num=None,
                    item_title=None,
                    tile_bounds=(116.38, 39.90, 116.40, 39.92),
                    available_dates=["2020-05-01", "2024-03-18"],
                )
            )
            self.assertIn("cm/px", dock._lbl_zoom_v.text())

            dock.prepare_filmstrip(
                1,
                [("2020-05-01", "2020-05-01"), ("2024-03-18", "2024-03-18")],
                "2024-03-18",
            )

            # Exercise expandable two-level multi-zoom tree: parent & child selection + double-click + clipboard
            self.assertTrue(dock._mz_tree.rootIsDecorated())
            # Update zoom_events signature to include 4th arg `item_source`
            preview_events: list[object] = []
            zoom_events: list[tuple[object, str, str, str]] = []
            dock.previewTileBounds.connect(preview_events.append)
            dock.zoomToTileRequested.connect(
                lambda b, s, d, src: zoom_events.append((b, s, d, src))
            )

            dock.set_point_dates(
                PointDatesResult.from_api_dict(
                    {
                        "ok": True,
                        "source": "google",
                        "lon": 116.39,
                        "lat": 39.91,
                        "min_zoom": 16,
                        "max_zoom": 17,
                        "all_dates": ["2020-05-01", "2024-03-18"],
                        "per_zoom": [
                            {
                                "zoom": 17,
                                "gsd_m": 0.916,
                                "tile_id": "30123",
                                "got_tile_id": "30123",
                                "is_fallback": False,
                                "tile_bounds": {
                                    "west": 116.38,
                                    "south": 39.90,
                                    "east": 116.40,
                                    "north": 39.92,
                                },
                                "date_count": 2,
                                "dates": ["2020-05-01", "2024-03-18"],
                                "dated_tiles": [
                                    {"date": "2020-05-01", "epoch": 12, "copyright": "Airbus"},
                                    {"date": "2024-03-18", "epoch": 42, "copyright": "Maxar"},
                                ],
                            },
                            {
                                "zoom": 16,
                                "gsd_m": 1.83,
                                "tile_id": "3012",
                                "got_tile_id": None,
                                "is_fallback": False,
                                "tile_bounds": {
                                    "west": 116.36,
                                    "south": 39.88,
                                    "east": 116.40,
                                    "north": 39.92,
                                },
                                "date_count": 0,
                                "dates": [],
                                "dated_tiles": [],
                            },
                        ],
                    }
                )
            )
            self.assertEqual(dock.multi_zoom_row_count(), 1)
            dock.set_native_levels_only(False)
            self.assertEqual(dock.multi_zoom_row_count(), 2)

            parent_item = dock._mz_tree.topLevelItem(0)
            self.assertIsNotNone(parent_item)
            assert parent_item is not None
            # Parent has 2 historical children sorted date descending
            self.assertEqual(parent_item.childCount(), 2)
            child_newest = parent_item.child(0)
            child_older = parent_item.child(1)
            self.assertEqual(child_newest.text(0), "2024-03-18")
            self.assertEqual(child_older.text(0), "2020-05-01")
            self.assertEqual(child_older.text(1), "Airbus")

            # Selecting parent previews tile bounds
            parent_item.setSelected(True)
            QCoreApplication.processEvents()
            self.assertEqual(len(preview_events), 1)

            # Selecting child also previews tile bounds
            parent_item.setExpanded(True)
            parent_item.setSelected(False)
            child_older.setSelected(True)
            QCoreApplication.processEvents()
            self.assertEqual(len(preview_events), 2)

            # Double-clicking parent zooms and switches to latest date (2024-03-18)
            dock._on_mz_item_double_clicked(parent_item, 0)
            self.assertEqual(zoom_events[-1][1], "2024-03-18")

            # Double-clicking older child zooms and switches directly to that exact child date (2020-05-01)
            dock._on_mz_item_double_clicked(child_older, 0)
            self.assertEqual(zoom_events[-1][1], "2020-05-01")

            # Clipboard formatting for child includes child's specific acquisition metadata + WKT
            row_payload = dock._extract_item_payload(child_older)
            self.assertIsNotNone(row_payload)
            assert row_payload is not None
            child_clip = json.loads(
                format_tile_metadata_clipboard(row_payload[0], "google", record=row_payload[1])
            )
            self.assertEqual(child_clip["date"], "2020-05-01")
            self.assertEqual(child_clip["epoch"], 12)
            self.assertEqual(child_clip["copyright"], "Airbus")
            self.assertIn("POLYGON((", child_clip["wkt"])

            # 5. Dual-source aggregated mode (`all` = Google + Esri) routing, HUD tags, Filmstrip & Tree
            state.set_source("all")
            self.assertEqual(state.source, "all")
            state.set_dates(
                [
                    DateEntry("2023-08-01", "google", 0.90),
                    DateEntry("2024-02-15", "wayback", 1.0, release_num=64776),
                    DateEntry("2024-09-10", "google", 0.95),
                ]
            )
            state.set_date("r64776", "2024-02-15", item_source="wayback")
            self.assertEqual(state.effective_render_source, "wayback")
            self.assertEqual(state.current_layer_spec().source, "wayback")
            self.assertEqual(hud._date_btn.text(), "2024-02-15 E")
            self.assertEqual(hud._date_btn.width(), date_btn_w_before)

            state.set_date("2024-09-10", "2024-09-10", item_source="google")
            self.assertEqual(state.effective_render_source, "google")
            self.assertEqual(state.current_layer_spec().source, "google")
            self.assertEqual(hud._date_btn.text(), "2024-09-10 G")
            self.assertEqual(hud._date_btn.width(), date_btn_w_before)
            self.assertIn("[E]", hud.dial._format_inline_badge(DateEntry("2024-02-15", "wayback", 1.0, release_num=64776)))
            self.assertIn("[G]", hud.dial._format_inline_badge(DateEntry("2024-09-10", "google", 0.95)))

            # Dual-source Filmstrip cards do not collide on identical dates
            dock.prepare_filmstrip(
                2,
                [
                    ("2024-02-15", "2024-02-15", "google"),
                    ("r64776", "2024-02-15", "wayback"),
                ],
                "r64776",
                "wayback",
            )
            self.assertIn("google:2024-02-15", dock._cards)
            self.assertIn("wayback:r64776", dock._cards)

            # Dual-source Identify two-level tree routes child bounds & source accurately
            wb_bounds = (116.37, 39.89, 116.41, 39.93)
            g_bounds = (116.38, 39.90, 116.40, 39.92)
            dock.set_point_dates(
                PointDatesResult.from_api_dict(
                    {
                        "ok": True,
                        "source": "all",
                        "lon": 116.39,
                        "lat": 39.91,
                        "min_zoom": 17,
                        "max_zoom": 17,
                        "all_dates": ["2024-02-15", "2024-09-10"],
                        "per_zoom": [
                            {
                                "zoom": 17,
                                "gsd_m": 0.916,
                                "tile_id": "30123",
                                "got_tile_id": "30123",
                                "is_fallback": False,
                                "tile_bounds": {
                                    "west": g_bounds[0],
                                    "south": g_bounds[1],
                                    "east": g_bounds[2],
                                    "north": g_bounds[3],
                                },
                                "date_count": 2,
                                "dates": ["2024-02-15", "2024-09-10"],
                                "dated_tiles": [
                                    {
                                        "date": "2024-02-15",
                                        "source": "wayback",
                                        "release_num": 64776,
                                        "copyright": "World Imagery (Wayback 2024-02-15)",
                                        "tile_id": "17/107913/49657",
                                        "tile_bounds": {
                                            "west": wb_bounds[0],
                                            "south": wb_bounds[1],
                                            "east": wb_bounds[2],
                                            "north": wb_bounds[3],
                                        },
                                    },
                                    {
                                        "date": "2024-09-10",
                                        "source": "google",
                                        "epoch": 55,
                                        "copyright": "Maxar",
                                        "tile_id": "30123",
                                        "tile_bounds": {
                                            "west": g_bounds[0],
                                            "south": g_bounds[1],
                                            "east": g_bounds[2],
                                            "north": g_bounds[3],
                                        },
                                    },
                                ],
                            }
                        ],
                    }
                )
            )
            all_parent = dock._mz_tree.topLevelItem(0)
            assert all_parent is not None
            self.assertEqual(all_parent.childCount(), 2)
            # Child 0 is newest (Google 2024-09-10), Child 1 is Wayback 2024-02-15
            c_google = all_parent.child(0)
            c_wb = all_parent.child(1)
            self.assertEqual(c_google.text(3), "Google")
            self.assertEqual(c_wb.text(3), "Wayback")
            self.assertEqual(c_wb.text(4), "17/107913/49657")
            dock._on_mz_item_double_clicked(c_wb, 0)
            self.assertEqual(zoom_events[-1][0], wb_bounds)
            self.assertEqual(zoom_events[-1][1], "r64776")
            self.assertEqual(zoom_events[-1][3], "wayback")

            QCoreApplication.processEvents()
            hud.cleanup()
            hud.deleteLater()
            dock.deleteLater()
        finally:
            mgr.stop()
            self.assertFalse(mgr.is_running)


if __name__ == "__main__":
    unittest.main(verbosity=2)
