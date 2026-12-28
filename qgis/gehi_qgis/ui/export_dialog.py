"""Native Quick Export dialog wired to `gehi-server` `/api/plan` and `/api/jobs/download`.

Provides AOI extraction (canvas extent, active vector layer, selected features, or custom
WGS84 bbox), imagery parameter selection with live GSD feedback, dry-run budget estimation,
and async job tracking with clean cancellation via `DELETE /api/jobs/{id}`.
"""

from __future__ import annotations

import json
import math
from pathlib import Path
from typing import Any

from qgis.PyQt.QtCore import QTimer, QUrl, pyqtSignal
from qgis.PyQt.QtNetwork import QNetworkAccessManager, QNetworkReply, QNetworkRequest
from qgis.PyQt.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDialog,
    QFileDialog,
    QFormLayout,
    QFrame,
    QGridLayout,
    QGroupBox,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QProgressBar,
    QPushButton,
    QSpinBox,
    QVBoxLayout,
    QWidget,
)

from ..compat import (
    FrameShape,
    KnownHeaders,
    NetworkAttribute,
    NetworkError,
    TextInteractionFlag,
    configure_loopback_nam,
    monospace_font,
)
from ..core.state import (
    MAX_ZOOM_LEVEL,
    PluginState,
    ServerInfo,
    format_gsd,
    gsd_meters_at_lat,
)
from ..i18n import tr

try:
    from qgis.core import (
        QgsCoordinateReferenceSystem,
        QgsCoordinateTransform,
        QgsProject,
        QgsVectorLayer,
    )
except Exception:  # pragma: no cover - allows standalone Qt unit testing outside QGIS
    QgsCoordinateReferenceSystem = None  # type: ignore[assignment]
    QgsCoordinateTransform = None  # type: ignore[assignment]
    QgsProject = None  # type: ignore[assignment]
    QgsVectorLayer = None  # type: ignore[assignment]

_POLL_INTERVAL_MS = 350

AOI_MODES: tuple[tuple[str, str], ...] = (
    ("canvas", "Current map canvas extent"),
    ("layer", "Active vector layer extent"),
    ("selection", "Selected features of active vector layer"),
    ("custom", "Custom bbox (W,S,E,N)"),
)

EXPORT_SOURCES: tuple[tuple[str, str], ...] = (
    ("google", "Google Historical"),
    ("wayback", "Esri Wayback"),
)

EXPORT_POLICIES: tuple[tuple[str, str], ...] = (
    ("on_or_before", "On or before"),
    ("exact", "Exact date only"),
    ("closest", "Closest date"),
    ("on_or_after", "On or after"),
)

EXPORT_FORMATS: tuple[tuple[str, str, str], ...] = (
    ("tif", "GeoTIFF (.tif)", ".tif"),
    ("gpkg", "GeoPackage (.gpkg)", ".gpkg"),
    ("mbtiles", "MBTiles (.mbtiles)", ".mbtiles"),
)

EXPORT_COMPRESSIONS: tuple[tuple[str, str], ...] = (
    ("jpeg_passthrough", "JPEG Passthrough"),
    ("deflate", "DEFLATE"),
    ("zstd", "ZSTD"),
    ("lzw", "LZW"),
    ("jpeg", "JPEG"),
)


def format_bytes_human(num_bytes: int | float | None) -> str:
    """Formats a byte count into a concise human-readable ASCII string (B, KiB, MiB, GiB, TiB)."""
    if num_bytes is None:
        return "--"
    try:
        val = float(num_bytes)
    except (TypeError, ValueError):
        return "--"
    if not math.isfinite(val) or val < 0.0:
        return "--"
    units = ("B", "KiB", "MiB", "GiB", "TiB")
    idx = 0
    while val >= 1024.0 and idx < len(units) - 1:
        val /= 1024.0
        idx += 1
    if idx == 0:
        return f"{int(round(val))} B"
    if val >= 100.0:
        return f"{val:.0f} {units[idx]}"
    if val >= 10.0:
        return f"{val:.1f} {units[idx]}"
    return f"{val:.2f} {units[idx]}"


def parse_bbox_str(text: str) -> tuple[float, float, float, float] | None:
    """Parses a `W,S,E,N` WGS84 bounding box string; returns None if invalid."""
    parts = [p.strip() for p in text.split(",")]
    if len(parts) != 4:
        return None
    try:
        west, south, east, north = (float(p) for p in parts)
    except ValueError:
        return None
    if not all(math.isfinite(v) for v in (west, south, east, north)):
        return None
    if west < -180.0 or east > 180.0 or west >= east:
        return None
    if south < -90.0 or north > 90.0 or south >= north:
        return None
    return west, south, east, north


def _normalize_export_source(source: str) -> str:
    return "wayback" if source.strip().lower() == "wayback" else "google"


def build_plan_payload(
    *,
    bbox: str | None = None,
    geojson: dict[str, Any] | None = None,
    zoom: int,
    source: str = "google",
    date: str = "latest",
    match_policy: str = "on_or_before",
    fallback_levels: int = 0,
    compression: str = "jpeg_passthrough",
    max_tiles: int | None = None,
    force_no_limit: bool = False,
) -> dict[str, Any]:
    """Builds a `POST /api/plan` JSON payload."""
    payload: dict[str, Any] = {
        "zoom": max(0, min(MAX_ZOOM_LEVEL, int(zoom))),
        "source": _normalize_export_source(source),
        "date": (date or "latest").strip() or "latest",
        "match_policy": (match_policy or "on_or_before").strip() or "on_or_before",
        "fallback_levels": max(0, min(8, int(fallback_levels))),
        "compression": (compression or "jpeg_passthrough").strip() or "jpeg_passthrough",
        "force_no_limit": bool(force_no_limit),
    }
    if geojson is not None:
        payload["geojson"] = geojson
    elif bbox is not None and bbox.strip():
        payload["bbox"] = bbox.strip()
    if max_tiles is not None:
        payload["max_tiles"] = max(1, int(max_tiles))
    return payload


def build_download_payload(
    *,
    out_path: str,
    bbox: str | None = None,
    geojson: dict[str, Any] | None = None,
    zoom: int,
    source: str = "google",
    date: str = "latest",
    match_policy: str = "on_or_before",
    fallback_levels: int = 0,
    compression: str = "jpeg_passthrough",
    jpeg_quality: int = 88,
    alpha: bool = False,
    clip_aoi: bool = False,
    overwrite: bool = False,
    world_file: bool = False,
    provenance_json: bool = True,
    stac_json: bool = False,
    pack: str = "tif",
    overviews: bool = False,
    cog: bool = False,
    force_no_limit: bool = False,
) -> dict[str, Any]:
    """Builds a `POST /api/jobs/download` JSON payload matching `DownloadJobRequest`."""
    clean_pack = (pack or "tif").strip().lower()
    if clean_pack not in ("tif", "gpkg", "mbtiles"):
        clean_pack = "tif"
    payload: dict[str, Any] = {
        "zoom": max(0, min(MAX_ZOOM_LEVEL, int(zoom))),
        "out_path": out_path.strip(),
        "source": _normalize_export_source(source),
        "date": (date or "latest").strip() or "latest",
        "match_policy": (match_policy or "on_or_before").strip() or "on_or_before",
        "fallback_levels": max(0, min(8, int(fallback_levels))),
        "compression": (compression or "jpeg_passthrough").strip() or "jpeg_passthrough",
        "jpeg_quality": max(40, min(100, int(jpeg_quality))),
        "alpha": bool(alpha),
        "clip_aoi": bool(clip_aoi),
        "overwrite": bool(overwrite),
        "world_file": bool(world_file),
        "provenance_json": bool(provenance_json),
        "stac_json": bool(stac_json),
        "pack": clean_pack,
        "overviews": bool(overviews),
        "cog": bool(cog),
        "force_no_limit": bool(force_no_limit),
    }
    if geojson is not None:
        payload["geojson"] = geojson
    elif bbox is not None and bbox.strip():
        payload["bbox"] = bbox.strip()
    return payload


def _extract_error_detail(raw: bytes, fallback: str) -> str:
    try:
        data = json.loads(raw.decode("utf-8"))
        if isinstance(data, dict):
            for key in ("error", "message", "detail"):
                val = data.get(key)
                if isinstance(val, str) and val.strip():
                    return val.strip()
    except Exception:
        pass
    return fallback


def format_plan_summary(plan: dict[str, Any]) -> str:
    """Formats a `POST /api/plan` result dict into a concise multi-line ASCII summary."""
    total_tiles = plan.get("total_tiles")
    cached_tiles = plan.get("cached_tiles")
    network_tiles = plan.get("network_tiles")
    width = plan.get("raster_width", plan.get("width"))
    height = plan.get("raster_height", plan.get("height"))
    est_bytes = plan.get("estimated_compressed_bytes", plan.get("estimated_bytes"))
    exact_ratio = plan.get("exact_date_ratio")
    actual_dates = plan.get("actual_dates", plan.get("dates"))
    budget_exceeded = bool(plan.get("budget_exceeded", False))
    recommended_zoom = plan.get("recommended_zoom")

    lines: list[str] = []
    if total_tiles is not None:
        tile_line = tr("Tiles: {total}", total=int(total_tiles))
        if cached_tiles is not None and network_tiles is not None:
            tile_line += f" ({int(cached_tiles)} cached, {int(network_tiles)} network)"
        if width is not None and height is not None:
            tile_line += f" | {int(width)} x {int(height)} px"
        lines.append(tile_line)

    size_parts: list[str] = [
        tr("Estimated size: {size}", size=format_bytes_human(est_bytes))
    ]
    if exact_ratio is not None:
        try:
            pct = max(0.0, min(100.0, float(exact_ratio) * 100.0))
            size_parts.append(tr("Exact-date match: {pct}%", pct=f"{pct:.1f}"))
        except (TypeError, ValueError):
            pass
    lines.append(" | ".join(size_parts))

    if isinstance(actual_dates, list) and actual_dates:
        clean_dates = [str(d) for d in actual_dates if d]
        if len(clean_dates) > 6:
            shown = ", ".join(clean_dates[:6]) + f" (+{len(clean_dates) - 6} more)"
        else:
            shown = ", ".join(clean_dates)
        lines.append(tr("Actual dates: {dates}", dates=shown))

    if budget_exceeded:
        if recommended_zoom is not None:
            lines.append(
                tr(
                    "Tile limit exceeded; recommended zoom: Z{z}.",
                    z=int(recommended_zoom),
                )
            )
        else:
            lines.append(tr("Tile limit exceeded for current AOI and zoom."))

    return "\n".join(lines) if lines else tr("Plan completed.")


class ExportDialog(QDialog):
    """Native quick-export dialog communicating with local `gehi-server`."""

    exportCompleted = pyqtSignal(str, bool)

    def __init__(
        self,
        iface: Any,
        state: PluginState,
        server_info: ServerInfo | None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._iface = iface
        self._state = state
        self._server_info = server_info

        self._nam = configure_loopback_nam(QNetworkAccessManager(self))
        self._plan_reply: QNetworkReply | None = None
        self._submit_reply: QNetworkReply | None = None
        self._poll_reply: QNetworkReply | None = None
        self._cancel_reply: QNetworkReply | None = None
        self._active_job_id: str | None = None
        self._active_out_path: str = ""
        self._active_load_flag: bool = True

        self._poll_timer = QTimer(self)
        self._poll_timer.setInterval(_POLL_INTERVAL_MS)
        self._poll_timer.timeout.connect(self._poll_active_job)

        self.setWindowTitle(tr("GEHi Quick Export"))
        self.setMinimumWidth(560)

        self._build_ui()
        self._populate_initial_values()
        self._sync_ui_state()

    def _build_ui(self) -> None:
        root = QVBoxLayout(self)
        root.setSpacing(10)

        # 1. Area of Interest
        aoi_group = QGroupBox(tr("Area of Interest"), self)
        aoi_form = QFormLayout(aoi_group)
        aoi_form.setSpacing(8)

        self._aoi_mode_combo = QComboBox(aoi_group)
        self._aoi_mode_combo.addItem(tr("Current map canvas extent"), "canvas")
        self._aoi_mode_combo.addItem(tr("Active vector layer extent"), "layer")
        self._aoi_mode_combo.addItem(
            tr("Selected features of active vector layer"),
            "selection",
        )
        self._aoi_mode_combo.addItem(tr("Custom bbox (W,S,E,N)"), "custom")
        self._aoi_mode_combo.currentIndexChanged.connect(self._on_aoi_mode_changed)
        aoi_form.addRow(tr("AOI source"), self._aoi_mode_combo)

        bbox_row = QHBoxLayout()
        bbox_row.setSpacing(6)
        self._bbox_edit = QLineEdit(aoi_group)
        self._bbox_edit.setFont(monospace_font(self.font()))
        self._bbox_edit.setPlaceholderText("west,south,east,north (EPSG:4326)")
        self._bbox_edit.textChanged.connect(self._update_gsd_label)
        self._refresh_aoi_btn = QPushButton(tr("Refresh"), aoi_group)
        self._refresh_aoi_btn.clicked.connect(self._refresh_aoi_extent)
        bbox_row.addWidget(self._bbox_edit, 1)
        bbox_row.addWidget(self._refresh_aoi_btn)
        aoi_form.addRow(tr("Bbox (W,S,E,N)"), bbox_row)

        self._aoi_note_label = QLabel("", aoi_group)
        self._aoi_note_label.setWordWrap(True)
        aoi_form.addRow("", self._aoi_note_label)
        root.addWidget(aoi_group)

        # 2. Imagery Parameters
        img_group = QGroupBox(tr("Imagery Parameters"), self)
        img_form = QFormLayout(img_group)
        img_form.setSpacing(8)

        self._source_combo = QComboBox(img_group)
        self._source_combo.addItem(tr("Google Historical"), "google")
        self._source_combo.addItem(tr("Esri Wayback"), "wayback")
        img_form.addRow(tr("Source"), self._source_combo)

        self._date_edit = QLineEdit(img_group)
        self._date_edit.setPlaceholderText(tr("YYYY-MM-DD, latest, or r<num>"))
        img_form.addRow(tr("Date"), self._date_edit)

        zoom_row = QHBoxLayout()
        zoom_row.setSpacing(8)
        self._zoom_spin = QSpinBox(img_group)
        self._zoom_spin.setRange(0, MAX_ZOOM_LEVEL)
        self._zoom_spin.valueChanged.connect(self._update_gsd_label)
        self._gsd_label = QLabel("--", img_group)
        self._gsd_label.setFont(monospace_font(self.font()))
        zoom_row.addWidget(self._zoom_spin)
        zoom_row.addWidget(self._gsd_label)
        zoom_row.addStretch(1)
        img_form.addRow(tr("Zoom"), zoom_row)

        self._policy_combo = QComboBox(img_group)
        self._policy_combo.addItem(tr("On or before"), "on_or_before")
        self._policy_combo.addItem(tr("Exact date only"), "exact")
        self._policy_combo.addItem(tr("Closest date"), "closest")
        self._policy_combo.addItem(tr("On or after"), "on_or_after")
        img_form.addRow(tr("Match policy"), self._policy_combo)

        self._fallback_spin = QSpinBox(img_group)
        self._fallback_spin.setRange(0, 8)
        img_form.addRow(tr("Fallback levels"), self._fallback_spin)

        root.addWidget(img_group)

        # 3. Output
        out_group = QGroupBox(tr("Output"), self)
        out_form = QFormLayout(out_group)
        out_form.setSpacing(8)

        self._format_combo = QComboBox(out_group)
        self._format_combo.addItem(tr("GeoTIFF (.tif)"), "tif")
        self._format_combo.addItem(tr("GeoPackage (.gpkg)"), "gpkg")
        self._format_combo.addItem(tr("MBTiles (.mbtiles)"), "mbtiles")
        self._format_combo.currentIndexChanged.connect(self._on_format_changed)
        out_form.addRow(tr("Format"), self._format_combo)

        self._compression_combo = QComboBox(out_group)
        self._compression_combo.addItem(tr("JPEG Passthrough"), "jpeg_passthrough")
        self._compression_combo.addItem(tr("DEFLATE"), "deflate")
        self._compression_combo.addItem(tr("ZSTD"), "zstd")
        self._compression_combo.addItem(tr("LZW"), "lzw")
        self._compression_combo.addItem(tr("JPEG"), "jpeg")
        out_form.addRow(tr("Compression"), self._compression_combo)

        opts_widget = QWidget(out_group)
        opts_grid = QGridLayout(opts_widget)
        opts_grid.setContentsMargins(0, 0, 0, 0)
        opts_grid.setHorizontalSpacing(14)
        opts_grid.setVerticalSpacing(4)

        self._overviews_chk = QCheckBox(tr("Overviews"), opts_widget)
        self._cog_chk = QCheckBox(tr("Cloud-Optimized (COG)"), opts_widget)
        self._stac_chk = QCheckBox(tr("STAC 1.0.0 sidecar"), opts_widget)
        self._provenance_chk = QCheckBox(tr("Provenance JSON"), opts_widget)
        self._provenance_chk.setChecked(True)
        self._overwrite_chk = QCheckBox(tr("Overwrite existing"), opts_widget)
        self._load_qgis_chk = QCheckBox(tr("Load result into QGIS"), opts_widget)
        self._load_qgis_chk.setChecked(True)

        opts_grid.addWidget(self._overviews_chk, 0, 0)
        opts_grid.addWidget(self._cog_chk, 0, 1)
        opts_grid.addWidget(self._stac_chk, 1, 0)
        opts_grid.addWidget(self._provenance_chk, 1, 1)
        opts_grid.addWidget(self._overwrite_chk, 2, 0)
        opts_grid.addWidget(self._load_qgis_chk, 2, 1)
        out_form.addRow(tr("Options"), opts_widget)

        path_row = QHBoxLayout()
        path_row.setSpacing(6)
        self._out_path_edit = QLineEdit(out_group)
        self._out_path_edit.setPlaceholderText(tr("Choose output file path..."))
        self._browse_out_btn = QPushButton(tr("Browse..."), out_group)
        self._browse_out_btn.clicked.connect(self._browse_output_path)
        path_row.addWidget(self._out_path_edit, 1)
        path_row.addWidget(self._browse_out_btn)
        out_form.addRow(tr("Output path"), path_row)

        root.addWidget(out_group)

        # 4. Plan Summary & Execution Progress
        summary_frame = QFrame(self)
        summary_frame.setFrameShape(FrameShape.StyledPanel)
        summary_layout = QVBoxLayout(summary_frame)
        summary_layout.setContentsMargins(8, 6, 8, 6)
        self._plan_label = QLabel(
            tr("Click Estimate (Plan) to preview tile count and size before exporting."),
            summary_frame,
        )
        self._plan_label.setWordWrap(True)
        self._plan_label.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
        summary_layout.addWidget(self._plan_label)
        root.addWidget(summary_frame)

        self._progress_bar = QProgressBar(self)
        self._progress_bar.setRange(0, 100)
        self._progress_bar.setValue(0)
        root.addWidget(self._progress_bar)

        self._status_label = QLabel(tr("Ready."), self)
        self._status_label.setWordWrap(True)
        root.addWidget(self._status_label)

        btn_row = QHBoxLayout()
        btn_row.setSpacing(8)
        self._plan_btn = QPushButton(tr("Estimate (Plan)"), self)
        self._plan_btn.clicked.connect(self._run_plan)
        btn_row.addWidget(self._plan_btn)
        btn_row.addStretch(1)

        self._export_btn = QPushButton(tr("Export"), self)
        self._export_btn.clicked.connect(self._start_export)
        btn_row.addWidget(self._export_btn)

        self._cancel_btn = QPushButton(tr("Cancel"), self)
        self._cancel_btn.clicked.connect(self._cancel_active_job)
        btn_row.addWidget(self._cancel_btn)

        self._close_btn = QPushButton(tr("Close"), self)
        self._close_btn.clicked.connect(self.reject)
        btn_row.addWidget(self._close_btn)

        root.addLayout(btn_row)

    def _populate_initial_values(self) -> None:
        concrete_src = _normalize_export_source(self._state.effective_render_source)
        src_idx = self._source_combo.findData(concrete_src)
        self._source_combo.setCurrentIndex(src_idx if src_idx >= 0 else 0)

        self._date_edit.setText(self._state.date or "latest")
        self._zoom_spin.setValue(max(0, min(MAX_ZOOM_LEVEL, int(self._state.canvas_zoom))))

        pol_idx = self._policy_combo.findData(self._state.policy)
        self._policy_combo.setCurrentIndex(pol_idx if pol_idx >= 0 else 0)
        self._fallback_spin.setValue(max(0, min(8, int(self._state.fallback))))

        self._refresh_aoi_extent()
        self._update_gsd_label()

    def _on_aoi_mode_changed(self, _index: int = 0) -> None:
        mode = str(self._aoi_mode_combo.currentData() or "canvas")
        self._refresh_aoi_btn.setEnabled(mode != "custom" and not self._is_job_running())
        if mode != "custom":
            self._refresh_aoi_extent()
        else:
            self._aoi_note_label.setText("")

    def _transform_extent_to_wgs84(
        self, rect: Any, src_crs: Any
    ) -> tuple[float, float, float, float] | None:
        if rect is None:
            return None
        try:
            if hasattr(rect, "isNull") and rect.isNull():
                return None
            if hasattr(rect, "isEmpty") and rect.isEmpty():
                return None
        except Exception:
            pass

        target_rect = rect
        if (
            QgsCoordinateReferenceSystem is not None
            and QgsCoordinateTransform is not None
            and QgsProject is not None
            and src_crs is not None
        ):
            try:
                wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
                if src_crs.isValid() and src_crs != wgs84:
                    xform = QgsCoordinateTransform(src_crs, wgs84, QgsProject.instance())
                    target_rect = xform.transformBoundingBox(rect)
            except Exception:
                return None

        try:
            west = max(-180.0, min(180.0, float(target_rect.xMinimum())))
            east = max(-180.0, min(180.0, float(target_rect.xMaximum())))
            south = max(-85.051128, min(85.051128, float(target_rect.yMinimum())))
            north = max(-85.051128, min(85.051128, float(target_rect.yMaximum())))
        except Exception:
            return None

        if not all(math.isfinite(v) for v in (west, south, east, north)):
            return None
        if west >= east or south >= north:
            return None
        return west, south, east, north

    def _refresh_aoi_extent(self) -> None:
        mode = str(self._aoi_mode_combo.currentData() or "canvas")
        if mode == "custom":
            self._aoi_note_label.setText("")
            return

        bbox: tuple[float, float, float, float] | None = None
        note = ""

        if mode == "canvas":
            canvas = self._iface.mapCanvas() if self._iface is not None and hasattr(self._iface, "mapCanvas") else None
            if canvas is not None and hasattr(canvas, "extent"):
                src_crs = None
                if hasattr(canvas, "mapSettings"):
                    try:
                        src_crs = canvas.mapSettings().destinationCrs()
                    except Exception:
                        src_crs = None
                bbox = self._transform_extent_to_wgs84(canvas.extent(), src_crs)
            if bbox is None:
                note = tr("Could not read current map canvas extent.")
        elif mode in ("layer", "selection"):
            layer = self._iface.activeLayer() if self._iface is not None and hasattr(self._iface, "activeLayer") else None
            is_vector = (
                layer is not None
                and (
                    (QgsVectorLayer is not None and isinstance(layer, QgsVectorLayer))
                    or (QgsVectorLayer is None and hasattr(layer, "boundingBoxOfSelected"))
                )
            )
            if not is_vector:
                note = tr("No active vector layer selected in QGIS.")
            elif mode == "selection":
                sel_count = int(layer.selectedFeatureCount()) if hasattr(layer, "selectedFeatureCount") else 0
                if sel_count <= 0:
                    note = tr("Active vector layer has no selected features.")
                else:
                    bbox = self._transform_extent_to_wgs84(layer.boundingBoxOfSelected(), layer.crs())
                    if bbox is None:
                        note = tr("Could not compute extent of selected features.")
            else:
                bbox = self._transform_extent_to_wgs84(layer.extent(), layer.crs())
                if bbox is None:
                    note = tr("Active vector layer extent is empty.")

        self._aoi_note_label.setText(note)
        if bbox is not None:
            west, south, east, north = bbox
            self._bbox_edit.setText(f"{west:.6f},{south:.6f},{east:.6f},{north:.6f}")

    def _current_center_lat(self) -> float:
        parsed = parse_bbox_str(self._bbox_edit.text().strip())
        if parsed is not None:
            return 0.5 * (parsed[1] + parsed[3])
        return self._state.canvas_center_lat

    def _update_gsd_label(self) -> None:
        z = int(self._zoom_spin.value())
        lat = self._current_center_lat()
        gsd = format_gsd(gsd_meters_at_lat(lat, z))
        self._gsd_label.setText(tr("Z{z} | {gsd}", z=z, gsd=gsd))

    def _current_extension(self) -> str:
        pack = str(self._format_combo.currentData() or "tif")
        for value, _label, ext in EXPORT_FORMATS:
            if value == pack:
                return ext
        return ".tif"

    def _on_format_changed(self, _index: int = 0) -> None:
        pack = str(self._format_combo.currentData() or "tif")
        is_tif = pack == "tif"
        self._compression_combo.setEnabled(is_tif and not self._is_job_running())
        self._cog_chk.setEnabled(is_tif and not self._is_job_running())

        current_path = self._out_path_edit.text().strip()
        if current_path:
            p = Path(current_path)
            if p.suffix.lower() in (".tif", ".tiff", ".gpkg", ".mbtiles"):
                self._out_path_edit.setText(str(p.with_suffix(self._current_extension())))

    def _browse_output_path(self) -> None:
        pack = str(self._format_combo.currentData() or "tif")
        if pack == "gpkg":
            filt = "GeoPackage (*.gpkg);;All files (*)"
        elif pack == "mbtiles":
            filt = "MBTiles (*.mbtiles);;All files (*)"
        else:
            filt = "GeoTIFF (*.tif *.tiff);;All files (*)"

        chosen, _ = QFileDialog.getSaveFileName(
            self,
            tr("Select output file"),
            self._out_path_edit.text().strip(),
            filt,
        )
        if chosen:
            p = Path(chosen)
            if not p.suffix:
                chosen = str(p.with_suffix(self._current_extension()))
            self._out_path_edit.setText(chosen)

    def _is_job_running(self) -> bool:
        return self._active_job_id is not None or self._submit_reply is not None

    def _sync_ui_state(self) -> None:
        running = self._is_job_running()
        has_server = self._server_info is not None
        is_tif = str(self._format_combo.currentData() or "tif") == "tif"
        is_custom_aoi = str(self._aoi_mode_combo.currentData() or "canvas") == "custom"

        for widget in (
            self._aoi_mode_combo,
            self._bbox_edit,
            self._source_combo,
            self._date_edit,
            self._zoom_spin,
            self._policy_combo,
            self._fallback_spin,
            self._format_combo,
            self._overviews_chk,
            self._stac_chk,
            self._provenance_chk,
            self._overwrite_chk,
            self._load_qgis_chk,
            self._out_path_edit,
            self._browse_out_btn,
        ):
            widget.setEnabled(not running)

        self._refresh_aoi_btn.setEnabled((not running) and (not is_custom_aoi))
        self._compression_combo.setEnabled((not running) and is_tif)
        self._cog_chk.setEnabled((not running) and is_tif)
        self._plan_btn.setEnabled(has_server and (not running) and (self._plan_reply is None))
        self._export_btn.setEnabled(has_server and (not running))
        self._cancel_btn.setEnabled(running or (self._plan_reply is not None))

    def _make_request(self, path: str, *, timeout_ms: int = 30_000) -> QNetworkRequest | None:
        if self._server_info is None:
            return None
        req = QNetworkRequest(QUrl(f"{self._server_info.url}{path}"))
        if self._server_info.token:
            req.setRawHeader(b"X-GEHi-Token", self._server_info.token.encode("utf-8"))
        if hasattr(req, "setTransferTimeout"):
            req.setTransferTimeout(timeout_ms)
        return req

    def _validate_bbox(self) -> str | None:
        raw = self._bbox_edit.text().strip()
        if parse_bbox_str(raw) is None:
            self._status_label.setText(
                tr("Please specify a valid WGS84 bounding box (west,south,east,north).")
            )
            return None
        return raw

    def _run_plan(self) -> None:
        if self._plan_reply is not None or self._is_job_running():
            return
        bbox_str = self._validate_bbox()
        if bbox_str is None:
            return
        req = self._make_request("/api/plan", timeout_ms=45_000)
        if req is None:
            self._status_label.setText(tr("Local service is not running."))
            return

        payload = build_plan_payload(
            bbox=bbox_str,
            zoom=int(self._zoom_spin.value()),
            source=str(self._source_combo.currentData() or "google"),
            date=self._date_edit.text().strip() or "latest",
            match_policy=str(self._policy_combo.currentData() or "on_or_before"),
            fallback_levels=int(self._fallback_spin.value()),
            compression=str(self._compression_combo.currentData() or "jpeg_passthrough"),
        )
        req.setHeader(KnownHeaders.ContentTypeHeader, "application/json")
        body = json.dumps(payload, separators=(",", ":")).encode("utf-8")

        self._plan_label.setText(tr("Calculating download plan..."))
        self._status_label.setText(tr("Running plan..."))
        reply = self._nam.post(req, body)
        self._plan_reply = reply
        self._sync_ui_state()
        reply.finished.connect(lambda r=reply: self._on_plan_finished(r))

    def _on_plan_finished(self, reply: QNetworkReply) -> None:
        if self._plan_reply is reply:
            self._plan_reply = None
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()
        self._sync_ui_state()

        if err == NetworkError.OperationCanceledError:
            self._status_label.setText(tr("Plan cancelled."))
            return
        if err != NetworkError.NoError or (http_status and http_status >= 400):
            detail = _extract_error_detail(
                raw, f"HTTP {http_status}" if http_status >= 400 else err_str
            )
            self._plan_label.setText(tr("Plan failed: {error}", error=detail))
            self._status_label.setText(tr("Plan failed."))
            return

        try:
            data = json.loads(raw.decode("utf-8"))
            plan = data.get("plan") if isinstance(data, dict) else None
            if not isinstance(plan, dict):
                raise ValueError("Unexpected /api/plan response")
            self._plan_label.setText(format_plan_summary(plan))
            self._status_label.setText(tr("Plan ready."))
        except Exception as exc:
            self._plan_label.setText(tr("Failed to parse plan: {error}", error=str(exc)))
            self._status_label.setText(tr("Plan failed."))

    def _start_export(self) -> None:
        if self._is_job_running():
            return
        bbox_str = self._validate_bbox()
        if bbox_str is None:
            return
        out_path = self._out_path_edit.text().strip()
        if not out_path:
            self._status_label.setText(tr("Please select an output file path."))
            return

        req = self._make_request("/api/jobs/download", timeout_ms=30_000)
        if req is None:
            self._status_label.setText(tr("Local service is not running."))
            return

        pack = str(self._format_combo.currentData() or "tif")
        payload = build_download_payload(
            out_path=out_path,
            bbox=bbox_str,
            zoom=int(self._zoom_spin.value()),
            source=str(self._source_combo.currentData() or "google"),
            date=self._date_edit.text().strip() or "latest",
            match_policy=str(self._policy_combo.currentData() or "on_or_before"),
            fallback_levels=int(self._fallback_spin.value()),
            compression=str(self._compression_combo.currentData() or "jpeg_passthrough"),
            jpeg_quality=int(self._state.quality),
            alpha=False,
            clip_aoi=False,
            overwrite=self._overwrite_chk.isChecked(),
            world_file=False,
            provenance_json=self._provenance_chk.isChecked(),
            stac_json=self._stac_chk.isChecked(),
            pack=pack,
            overviews=self._overviews_chk.isChecked(),
            cog=(pack == "tif" and self._cog_chk.isChecked()),
            force_no_limit=False,
        )
        req.setHeader(KnownHeaders.ContentTypeHeader, "application/json")
        body = json.dumps(payload, separators=(",", ":")).encode("utf-8")

        self._active_out_path = out_path
        self._active_load_flag = self._load_qgis_chk.isChecked()
        self._progress_bar.setRange(0, 0)
        self._status_label.setText(tr("Submitting export job..."))

        reply = self._nam.post(req, body)
        self._submit_reply = reply
        self._sync_ui_state()
        reply.finished.connect(lambda r=reply: self._on_submit_finished(r))

    def _on_submit_finished(self, reply: QNetworkReply) -> None:
        if self._submit_reply is reply:
            self._submit_reply = None
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if err == NetworkError.OperationCanceledError:
            self._finish_job_ui(tr("Export cancelled."), reset_bar=True)
            return
        if err != NetworkError.NoError or (http_status and http_status >= 400):
            detail = _extract_error_detail(
                raw, f"HTTP {http_status}" if http_status >= 400 else err_str
            )
            self._finish_job_ui(
                tr("Failed to start export job: {error}", error=detail),
                reset_bar=True,
            )
            return

        try:
            data = json.loads(raw.decode("utf-8"))
            job_id = str(data.get("job_id", "")).strip() if isinstance(data, dict) else ""
            if not job_id:
                raise ValueError("Missing job_id in server response")
        except Exception as exc:
            self._finish_job_ui(
                tr("Invalid job response: {error}", error=str(exc)),
                reset_bar=True,
            )
            return

        self._active_job_id = job_id
        self._progress_bar.setRange(0, 100)
        self._progress_bar.setValue(0)
        self._status_label.setText(tr("Export running (job {job_id})...", job_id=job_id))
        self._sync_ui_state()
        self._poll_timer.start()
        self._poll_active_job()

    def _poll_active_job(self) -> None:
        if not self._active_job_id or self._poll_reply is not None:
            return
        req = self._make_request(f"/api/jobs/{self._active_job_id}", timeout_ms=10_000)
        if req is None:
            self._finish_job_ui(tr("Local service disconnected."), reset_bar=True)
            return
        job_id = self._active_job_id
        reply = self._nam.get(req)
        self._poll_reply = reply
        reply.finished.connect(lambda r=reply, jid=job_id: self._on_poll_finished(r, jid))

    def _on_poll_finished(self, reply: QNetworkReply, job_id: str) -> None:
        if self._poll_reply is reply:
            self._poll_reply = None
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if job_id != self._active_job_id or err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError or (http_status and http_status >= 400):
            detail = _extract_error_detail(
                raw, f"HTTP {http_status}" if http_status >= 400 else err_str
            )
            self._finish_job_ui(
                tr("Job status polling failed: {error}", error=detail),
                reset_bar=True,
            )
            return

        try:
            snap = json.loads(raw.decode("utf-8"))
            if not isinstance(snap, dict):
                return
        except Exception:
            return

        prog = snap.get("last_progress")
        if isinstance(prog, dict):
            completed = int(prog.get("completed", 0) or 0)
            total = int(prog.get("total", 0) or 0)
            phase = str(prog.get("phase", "") or "").strip()
            msg = str(prog.get("message", "") or "").strip()
            if total > 0:
                self._progress_bar.setRange(0, 100)
                pct = max(0, min(100, int((completed * 100) / total)))
                self._progress_bar.setValue(pct)
                detail_msg = msg or phase or tr("Exporting")
                self._status_label.setText(f"{detail_msg} ({completed}/{total}, {pct}%)")
            else:
                self._progress_bar.setRange(0, 0)
                if msg or phase:
                    self._status_label.setText(msg or phase)

        status = str(snap.get("status", "")).strip().lower()
        if status == "completed":
            result = snap.get("result")
            final_path = self._active_out_path
            if isinstance(result, dict):
                reported_path = result.get("out_path")
                if isinstance(reported_path, str) and reported_path.strip():
                    final_path = reported_path.strip()
            self._poll_timer.stop()
            self._active_job_id = None
            self._progress_bar.setRange(0, 100)
            self._progress_bar.setValue(100)
            self._status_label.setText(tr("Export completed: {path}", path=final_path))
            self._sync_ui_state()
            self.exportCompleted.emit(final_path, self._active_load_flag)
        elif status == "failed":
            err_msg = str(snap.get("error") or tr("Unknown server error"))
            self._finish_job_ui(tr("Export failed: {error}", error=err_msg), reset_bar=True)
        elif status == "cancelled":
            self._finish_job_ui(tr("Export cancelled."), reset_bar=True)

    def _finish_job_ui(self, message: str, *, reset_bar: bool = False) -> None:
        self._poll_timer.stop()
        self._active_job_id = None
        if reset_bar:
            self._progress_bar.setRange(0, 100)
            self._progress_bar.setValue(0)
        self._status_label.setText(message)
        self._sync_ui_state()

    def _cancel_active_job(self) -> None:
        if self._plan_reply is not None:
            reply = self._plan_reply
            self._plan_reply = None
            try:
                reply.abort()
            except Exception:
                pass
        if self._submit_reply is not None:
            reply = self._submit_reply
            self._submit_reply = None
            try:
                reply.abort()
            except Exception:
                pass
        if self._active_job_id:
            job_id = self._active_job_id
            req = self._make_request(f"/api/jobs/{job_id}", timeout_ms=10_000)
            if req is not None:
                self._status_label.setText(tr("Cancelling export job..."))
                c_reply = self._nam.deleteResource(req)
                self._cancel_reply = c_reply
                c_reply.finished.connect(lambda r=c_reply: self._on_cancel_finished(r))
        self._sync_ui_state()

    def _on_cancel_finished(self, reply: QNetworkReply) -> None:
        if self._cancel_reply is reply:
            self._cancel_reply = None
        reply.deleteLater()

    def _abort_all_network(self) -> None:
        self._poll_timer.stop()
        if self._active_job_id:
            req = self._make_request(f"/api/jobs/{self._active_job_id}", timeout_ms=5_000)
            if req is not None:
                c_reply = self._nam.deleteResource(req)
                c_reply.finished.connect(c_reply.deleteLater)
            self._active_job_id = None
        for attr in ("_plan_reply", "_submit_reply", "_poll_reply", "_cancel_reply"):
            reply = getattr(self, attr, None)
            if reply is not None:
                setattr(self, attr, None)
                try:
                    reply.abort()
                except Exception:
                    pass
                reply.deleteLater()

    def reject(self) -> None:
        self._abort_all_network()
        super().reject()

    def closeEvent(self, event: Any) -> None:  # noqa: N802
        self._abort_all_network()
        super().closeEvent(event)
