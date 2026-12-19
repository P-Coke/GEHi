"""Layer 1 on-demand Tile Identify dock widget with Point Filmstrip and multi-zoom tile table.

Design guarantees:
- Pure Qt code, zero .ui files, zero emojis or decorative Unicode symbols.
- Strictly derives every color from QPalette for native Light/Gray/Night Mapping integration.
- Concise 2-4 character status badges with a subtle painted dot; collapsible multi-zoom & details.
"""

from __future__ import annotations

import json
from typing import Any

from qgis.PyQt.QtCore import QPoint, QSize, pyqtSignal
from qgis.PyQt.QtGui import QColor, QImage, QPainter, QPixmap
from qgis.PyQt.QtWidgets import (
    QApplication,
    QCheckBox,
    QDockWidget,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QMenu,
    QScrollArea,
    QToolButton,
    QTreeWidget,
    QTreeWidgetItem,
    QVBoxLayout,
    QWidget,
)

from ..compat import (
    Align,
    ArrowType,
    AspectRatioMode,
    ContextMenuPolicy,
    CursorShape,
    EditTrigger,
    EventType,
    FrameShape,
    HeaderResizeMode,
    ItemDataRole,
    MouseButton,
    PenStyle,
    QAction,
    RenderHint,
    ScrollBarPolicy,
    SelectionBehavior,
    SelectionMode,
    SizePolicy,
    TextInteractionFlag,
    ToolButtonStyle,
    TransformationMode,
    derive_hud_colors,
    exec_menu,
    load_icon,
    make_size_policy,
    monospace_font,
    rgba_css,
)
from ..core.state import (
    IdentifyResult,
    PointDateRecord,
    PointDatesResult,
    PointZoomSummary,
    format_gsd,
    gsd_meters_at_lat,
)
from ..i18n import tr

_THUMB_SIZE = 104
_MAX_FILMSTRIP_ITEMS = 24


def format_tile_metadata_clipboard(
    row: PointZoomSummary,
    source: str,
    *,
    record: PointDateRecord | None = None,
) -> str:
    """Formats a multi-zoom parent row or specific historical child row as JSON + WKT."""
    target_rec = record if record is not None else row.latest_record
    eff_source = (
        record.effective_source
        if record is not None
        else (target_rec.effective_source if source == "all" and target_rec is not None else source)
    )
    eff_tile_id = (record.tile_id if record is not None and record.tile_id else None) or row.tile_id
    eff_bounds = (
        record.tile_bounds
        if record is not None and record.tile_bounds is not None
        else row.tile_bounds
    )
    payload: dict[str, Any] = {
        "source": eff_source,
        "zoom": row.zoom,
        "gsd_m": round(row.gsd_m, 4),
        "tile_id": eff_tile_id,
        "got_tile_id": (record.tile_id if record is not None and record.tile_id else row.got_tile_id),
        "is_fallback": row.is_fallback,
        "date_count": row.date_count,
        "date": target_rec.date if target_rec is not None else None,
    }
    if target_rec is not None:
        if target_rec.epoch is not None:
            payload["epoch"] = target_rec.epoch
        if target_rec.provider_id is not None:
            payload["provider_id"] = target_rec.provider_id
        if target_rec.copyright:
            payload["copyright"] = target_rec.copyright
        if target_rec.release_num is not None:
            payload["release_num"] = target_rec.release_num
    if record is None:
        payload["dates"] = list(row.dates)
    if eff_bounds is not None:
        w, s, e, n = eff_bounds
        payload["tile_bounds"] = {
            "west": round(w, 6),
            "south": round(s, 6),
            "east": round(e, 6),
            "north": round(n, 6),
        }
        payload["wkt"] = (
            f"POLYGON(({w:.6f} {s:.6f}, {e:.6f} {s:.6f}, "
            f"{e:.6f} {n:.6f}, {w:.6f} {n:.6f}, {w:.6f} {s:.6f}))"
        )
    return json.dumps(payload, indent=2, ensure_ascii=False)


class _StatusBadge(QWidget):
    """Minimal native badge with a subtle painted dot and 2-4 character label."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._dot_color = QColor("#6e97c4")
        layout = QHBoxLayout(self)
        layout.setContentsMargins(6, 2, 7, 2)
        layout.setSpacing(5)

        self._dot = _ColorDot(self)
        self._label = QLabel("", self)
        layout.addWidget(self._dot)
        layout.addWidget(self._label)
        self.setSizePolicy(make_size_policy(SizePolicy.Fixed, SizePolicy.Fixed))

    def set_status(self, text: str, color: QColor) -> None:
        self._dot_color = QColor(color)
        self._dot.set_color(self._dot_color)
        self._label.setText(text)
        border_css = rgba_css(color, 130)
        bg_css = rgba_css(color, 26)
        self.setStyleSheet(
            f"QWidget {{ border: 1px solid {border_css}; border-radius: 3px; background: {bg_css}; }}"
            "QLabel { border: none; background: transparent; }"
        )


class _ColorDot(QWidget):
    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._color = QColor("#6e97c4")
        self.setFixedSize(7, 7)

    def set_color(self, color: QColor) -> None:
        self._color = QColor(color)
        self.update()

    def paintEvent(self, _event: Any) -> None:  # noqa: N802
        p = QPainter(self)
        p.setRenderHint(RenderHint.Antialiasing, True)
        p.setPen(PenStyle.NoPen)
        p.setBrush(self._color)
        p.drawEllipse(0, 0, 7, 7)


class _FilmstripCard(QFrame):
    """Clickable historical thumbnail card with skeleton placeholder state."""

    clicked = pyqtSignal(str, str, str)  # (date_selector, display_date, item_source)

    def __init__(
        self,
        date_selector: str,
        display_date: str,
        *,
        item_source: str = "",
        show_source_tag: bool = False,
        is_current: bool = False,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self.date_selector = date_selector
        self.display_date = display_date
        self.item_source = item_source
        self._is_current = is_current
        self._has_image = False

        self.setCursor(CursorShape.PointingHand)
        self.setFixedWidth(_THUMB_SIZE + 8)
        src_hint = (
            tr("Esri Wayback")
            if item_source == "wayback"
            else (tr("Google Historical") if item_source == "google" else "")
        )
        tip_head = f"{display_date} ({src_hint})" if src_hint else display_date
        self.setToolTip(f"{tip_head}\n{tr('Click a thumbnail to switch canvas to that date')}")

        layout = QVBoxLayout(self)
        layout.setContentsMargins(3, 3, 3, 4)
        layout.setSpacing(3)

        self._img_label = QLabel(self)
        self._img_label.setFixedSize(_THUMB_SIZE, _THUMB_SIZE)
        self._img_label.setAlignment(Align.Center)
        layout.addWidget(self._img_label)

        caption = display_date
        if show_source_tag and item_source in ("google", "wayback"):
            caption = f"{display_date} {'E' if item_source == 'wayback' else 'G'}"
        self._date_label = QLabel(caption, self)
        self._date_label.setAlignment(Align.Center)
        self._date_label.setFont(monospace_font(QApplication.font(), -2 if show_source_tag else -1))
        layout.addWidget(self._date_label)

        self.apply_theme()

    def set_current(self, is_current: bool) -> None:
        if self._is_current != is_current:
            self._is_current = is_current
            self.apply_theme()

    def set_image_bytes(self, data: bytes) -> None:
        img = QImage.fromData(data)
        if img.isNull():
            self.set_failed()
            return
        pm = QPixmap.fromImage(img).scaled(
            QSize(_THUMB_SIZE, _THUMB_SIZE),
            AspectRatioMode.KeepAspectRatio,
            TransformationMode.SmoothTransformation,
        )
        self._img_label.setPixmap(pm)
        self._has_image = True

    def set_failed(self) -> None:
        self._img_label.setPixmap(QPixmap())
        self._img_label.setText("--")
        self._has_image = False

    def apply_theme(self) -> None:
        colors = derive_hud_colors(self.palette())
        if self._is_current:
            border = rgba_css(colors["highlight"], 235)
            bg = rgba_css(colors["highlight"], 28)
        else:
            border = rgba_css(colors["border"], 140)
            bg = rgba_css(colors["pill_bg"], 150)
        placeholder = rgba_css(colors["track"], 90)
        self.setStyleSheet(
            f"_FilmstripCard {{ border: 1px solid {border}; border-radius: 4px; background: {bg}; }}"
            f"QLabel {{ border: none; background: transparent; }}"
        )
        if not self._has_image:
            self._img_label.setStyleSheet(
                f"QLabel {{ background: {placeholder}; border-radius: 2px; }}"
            )
        else:
            self._img_label.setStyleSheet("QLabel { background: transparent; }")

    def mouseReleaseEvent(self, event: Any) -> None:  # noqa: N802
        if event.button() == MouseButton.LeftButton:
            self.clicked.emit(self.date_selector, self.display_date, self.item_source)
        super().mouseReleaseEvent(event)


class _HorizontalScrollArea(QScrollArea):
    """QScrollArea converting vertical mouse wheel ticks into horizontal filmstrip scrolling."""

    def wheelEvent(self, event: Any) -> None:  # noqa: N802
        delta = event.angleDelta().y()
        if delta != 0:
            bar = self.horizontalScrollBar()
            bar.setValue(bar.value() - delta)
            event.accept()
            return
        super().wheelEvent(event)


class IdentifyDock(QDockWidget):
    """On-demand side dock showing Tile Identify metadata, Point Filmstrip, and multi-zoom table."""

    dateSelected = pyqtSignal(str, str, str)  # (date_selector, display_date, item_source)
    previewTileBounds = pyqtSignal(object)  # tuple[float, float, float, float]
    zoomToTileRequested = pyqtSignal(object, str, str, str)  # (bounds, sel, disp, item_source)
    panToTileRequested = pyqtSignal(object)  # tuple[float, float, float, float]
    switchDateAndLockRequested = pyqtSignal(str, str, int, object, str)  # (sel, disp, z, bounds, src)

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(tr("Tile Identify"), parent)
        self.setObjectName("GehiIdentifyDock")
        self._result: IdentifyResult | None = None
        self._point_dates: PointDatesResult | None = None
        self._filmstrip_gen: int = 0
        self._cards: dict[str, _FilmstripCard] = {}
        self._applying_theme: bool = False

        outer_scroll = QScrollArea(self)
        outer_scroll.setWidgetResizable(True)
        outer_scroll.setFrameShape(FrameShape.NoFrame)
        outer_scroll.setHorizontalScrollBarPolicy(ScrollBarPolicy.AlwaysOff)

        root = QWidget(outer_scroll)
        root_layout = QVBoxLayout(root)
        root_layout.setContentsMargins(10, 10, 10, 10)
        root_layout.setSpacing(10)

        # Prompt / loading hint
        self._hint_label = QLabel(
            tr(
                "Click any point on the map canvas to inspect tile metadata. "
                "Hold Alt while moving for quick readout."
            ),
            root,
        )
        self._hint_label.setWordWrap(True)
        root_layout.addWidget(self._hint_label)

        # Summary header card
        self._summary_widget = QWidget(root)
        sum_layout = QVBoxLayout(self._summary_widget)
        sum_layout.setContentsMargins(0, 0, 0, 0)
        sum_layout.setSpacing(6)

        top_row = QHBoxLayout()
        top_row.setContentsMargins(0, 0, 0, 0)
        top_row.setSpacing(8)

        self._date_heading = QLabel("--", self._summary_widget)
        date_font = monospace_font(QApplication.font(), 2)
        date_font.setBold(True)
        self._date_heading.setFont(date_font)
        self._date_heading.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
        top_row.addWidget(self._date_heading)

        self._badge = _StatusBadge(self._summary_widget)
        top_row.addWidget(self._badge)
        top_row.addStretch(1)
        sum_layout.addLayout(top_row)

        meta_grid = QGridLayout()
        meta_grid.setContentsMargins(0, 0, 0, 0)
        meta_grid.setHorizontalSpacing(10)
        meta_grid.setVerticalSpacing(4)

        self._lbl_source_k = QLabel(tr("Source"), self._summary_widget)
        self._lbl_source_v = QLabel("--", self._summary_widget)
        self._lbl_provider_k = QLabel(tr("Provider"), self._summary_widget)
        self._lbl_provider_v = QLabel("--", self._summary_widget)
        self._lbl_provider_v.setWordWrap(True)
        self._lbl_zoom_k = QLabel(tr("Zoom"), self._summary_widget)
        self._lbl_zoom_v = QLabel("--", self._summary_widget)
        self._lbl_zoom_v.setFont(monospace_font(QApplication.font(), 0))

        for row, (k, v) in enumerate(
            (
                (self._lbl_source_k, self._lbl_source_v),
                (self._lbl_provider_k, self._lbl_provider_v),
                (self._lbl_zoom_k, self._lbl_zoom_v),
            )
        ):
            v.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
            meta_grid.addWidget(k, row, 0, Align.Top | Align.Left)
            meta_grid.addWidget(v, row, 1, Align.Top | Align.Left)
        meta_grid.setColumnStretch(1, 1)
        sum_layout.addLayout(meta_grid)

        self._summary_widget.hide()
        root_layout.addWidget(self._summary_widget)

        # Divider
        sep1 = QFrame(root)
        sep1.setFrameShape(FrameShape.HLine)
        root_layout.addWidget(sep1)

        # Point Filmstrip section
        self._filmstrip_title = QLabel(tr("Point Filmstrip"), root)
        fs_font = QApplication.font()
        fs_font.setBold(True)
        self._filmstrip_title.setFont(fs_font)
        root_layout.addWidget(self._filmstrip_title)

        self._filmstrip_empty = QLabel(
            tr("No historical dates available at this point"), root
        )
        self._filmstrip_empty.setWordWrap(True)
        self._filmstrip_empty.hide()
        root_layout.addWidget(self._filmstrip_empty)

        self._filmstrip_scroll = _HorizontalScrollArea(root)
        self._filmstrip_scroll.setWidgetResizable(True)
        self._filmstrip_scroll.setFrameShape(FrameShape.NoFrame)
        self._filmstrip_scroll.setVerticalScrollBarPolicy(ScrollBarPolicy.AlwaysOff)
        self._filmstrip_scroll.setHorizontalScrollBarPolicy(ScrollBarPolicy.AsNeeded)
        self._filmstrip_scroll.setFixedHeight(_THUMB_SIZE + 44)

        self._filmstrip_container = QWidget(self._filmstrip_scroll)
        self._filmstrip_layout = QHBoxLayout(self._filmstrip_container)
        self._filmstrip_layout.setContentsMargins(0, 2, 0, 2)
        self._filmstrip_layout.setSpacing(6)
        self._filmstrip_layout.addStretch(1)
        self._filmstrip_scroll.setWidget(self._filmstrip_container)
        self._filmstrip_scroll.hide()
        root_layout.addWidget(self._filmstrip_scroll)

        # Divider
        sep_mz = QFrame(root)
        sep_mz.setFrameShape(FrameShape.HLine)
        root_layout.addWidget(sep_mz)

        # Collapsible Multi-zoom tile list section
        mz_header = QHBoxLayout()
        mz_header.setContentsMargins(0, 0, 0, 0)
        mz_header.setSpacing(6)

        self._mz_toggle = QToolButton(root)
        self._mz_toggle.setAutoRaise(True)
        self._mz_toggle.setCheckable(True)
        self._mz_toggle.setChecked(True)
        self._mz_toggle.setArrowType(ArrowType.DownArrow)
        self._mz_toggle.setToolButtonStyle(ToolButtonStyle.TextBesideIcon)
        self._mz_toggle.setText(tr("Multi-zoom tile list"))
        self._mz_toggle.toggled.connect(self._on_mz_toggled)
        mz_header.addWidget(self._mz_toggle)
        mz_header.addStretch(1)

        self._mz_native_only = QCheckBox(tr("Native levels only"), root)
        self._mz_native_only.setChecked(True)
        self._mz_native_only.toggled.connect(self._rebuild_point_dates_table)
        mz_header.addWidget(self._mz_native_only)
        root_layout.addLayout(mz_header)

        self._mz_box = QWidget(root)
        mz_layout = QVBoxLayout(self._mz_box)
        mz_layout.setContentsMargins(0, 0, 0, 0)
        mz_layout.setSpacing(4)

        self._mz_status = QLabel(tr("Click canvas to load cross-zoom tiles"), self._mz_box)
        self._mz_status.setWordWrap(True)
        mz_layout.addWidget(self._mz_status)

        self._mz_tree = QTreeWidget(self._mz_box)
        self._mz_tree.setColumnCount(5)
        self._mz_tree.setHeaderLabels(
            [
                tr("Zoom / Date"),
                tr("GSD / Provider"),
                tr("Dates / Epoch"),
                tr("Status"),
                tr("Tile ID"),
            ]
        )
        self._mz_tree.setRootIsDecorated(True)
        self._mz_tree.setIndentation(16)
        self._mz_tree.setExpandsOnDoubleClick(False)
        self._mz_tree.setAlternatingRowColors(True)
        self._mz_tree.setUniformRowHeights(True)
        self._mz_tree.setSelectionMode(SelectionMode.SingleSelection)
        self._mz_tree.setSelectionBehavior(SelectionBehavior.SelectRows)
        self._mz_tree.setEditTriggers(EditTrigger.NoEditTriggers)
        self._mz_tree.setContextMenuPolicy(ContextMenuPolicy.CustomContextMenu)
        self._mz_tree.setMinimumHeight(160)
        self._mz_tree.setMaximumHeight(300)
        hdr = self._mz_tree.header()
        if hdr is not None:
            hdr.setStretchLastSection(True)
            for col in range(4):
                hdr.setSectionResizeMode(col, HeaderResizeMode.ResizeToContents)
            hdr.setSectionResizeMode(4, HeaderResizeMode.Interactive)
        self._mz_tree.itemSelectionChanged.connect(self._on_mz_selection_changed)
        self._mz_tree.itemDoubleClicked.connect(self._on_mz_item_double_clicked)
        self._mz_tree.customContextMenuRequested.connect(self._show_mz_context_menu)
        self._mz_tree.hide()
        mz_layout.addWidget(self._mz_tree)

        root_layout.addWidget(self._mz_box)

        # Divider
        sep2 = QFrame(root)
        sep2.setFrameShape(FrameShape.HLine)
        root_layout.addWidget(sep2)

        # Collapsible technical details
        details_header = QHBoxLayout()
        details_header.setContentsMargins(0, 0, 0, 0)
        details_header.setSpacing(4)

        self._details_toggle = QToolButton(root)
        self._details_toggle.setAutoRaise(True)
        self._details_toggle.setCheckable(True)
        self._details_toggle.setChecked(False)
        self._details_toggle.setArrowType(ArrowType.RightArrow)
        self._details_toggle.setToolButtonStyle(ToolButtonStyle.TextBesideIcon)
        self._details_toggle.setText(tr("Technical details"))
        self._details_toggle.toggled.connect(self._on_details_toggled)
        details_header.addWidget(self._details_toggle)
        details_header.addStretch(1)

        self._copy_btn = QToolButton(root)
        self._copy_btn.setAutoRaise(True)
        self._copy_btn.setToolButtonStyle(ToolButtonStyle.IconOnly)
        self._copy_btn.setIcon(load_icon(theme_names=("mActionEditCopy.svg",)))
        self._copy_btn.setToolTip(tr("Copy"))
        self._copy_btn.clicked.connect(self._copy_technical_details)
        self._copy_btn.setEnabled(False)
        details_header.addWidget(self._copy_btn)
        root_layout.addLayout(details_header)

        self._details_box = QWidget(root)
        self._details_grid = QGridLayout(self._details_box)
        self._details_grid.setContentsMargins(4, 2, 4, 2)
        self._details_grid.setHorizontalSpacing(10)
        self._details_grid.setVerticalSpacing(3)
        self._details_box.hide()
        root_layout.addWidget(self._details_box)

        root_layout.addStretch(1)
        outer_scroll.setWidget(root)
        self.setWidget(outer_scroll)
        self.setMinimumWidth(310)
        self._apply_theme()

    def retranslate_ui(self) -> None:
        self.setWindowTitle(tr("Tile Identify"))
        self._lbl_source_k.setText(tr("Source"))
        self._lbl_provider_k.setText(tr("Provider"))
        self._lbl_zoom_k.setText(tr("Zoom"))
        self._filmstrip_title.setText(tr("Point Filmstrip"))
        self._filmstrip_empty.setText(tr("No historical dates available at this point"))
        self._mz_toggle.setText(tr("Multi-zoom tile list"))
        self._mz_native_only.setText(tr("Native levels only"))
        self._mz_tree.setHeaderLabels(
            [
                tr("Zoom / Date"),
                tr("GSD / Provider"),
                tr("Dates / Epoch"),
                tr("Status"),
                tr("Tile ID"),
            ]
        )
        self._details_toggle.setText(tr("Technical details"))
        self._copy_btn.setToolTip(tr("Copy"))
        if self._result is not None:
            self.set_result(self._result)
        else:
            self._hint_label.setText(
                tr(
                    "Click any point on the map canvas to inspect tile metadata. "
                    "Hold Alt while moving for quick readout."
                )
            )
        if self._point_dates is not None:
            self._rebuild_point_dates_table()
        else:
            self._mz_status.setText(tr("Click canvas to load cross-zoom tiles"))

    def show_loading(self) -> None:
        self._hint_label.setText(tr("Querying tile metadata..."))
        self._hint_label.show()

    def show_error(self, message: str) -> None:
        self._hint_label.setText(message)
        self._hint_label.show()

    def show_point_dates_loading(self) -> None:
        self._point_dates = None
        self._mz_tree.clear()
        self._mz_tree.hide()
        self._mz_status.setText(tr("Loading multi-zoom tiles..."))
        self._mz_status.show()

    def show_point_dates_error(self, message: str) -> None:
        self._mz_tree.clear()
        self._mz_tree.hide()
        self._mz_status.setText(message)
        self._mz_status.show()

    def set_point_dates(self, result: PointDatesResult) -> None:
        self._point_dates = result
        self._rebuild_point_dates_table()

    def multi_zoom_row_count(self) -> int:
        return self._mz_tree.topLevelItemCount()

    def set_native_levels_only(self, enabled: bool) -> None:
        self._mz_native_only.setChecked(enabled)

    def set_result(self, result: IdentifyResult) -> None:
        self._result = result
        colors = derive_hud_colors(self.palette())

        if not result.found:
            self._summary_widget.hide()
            self._hint_label.setText(tr("No tile found at this location"))
            self._hint_label.show()
            self._copy_btn.setEnabled(False)
            self._populate_details(result)
            return

        self._hint_label.hide()
        self._summary_widget.show()
        self._copy_btn.setEnabled(True)

        date_text = result.actual_date or (
            tr("Base layer") if result.is_default_layer else tr("Unknown")
        )
        self._date_heading.setText(date_text)

        # Concise 2-4 char semantic badge
        if result.is_default_layer:
            self._badge.set_status(tr("Base layer"), colors["status_muted"])
        elif result.is_fallback_zoom:
            self._badge.set_status(tr("Zoom fallback"), colors["status_warn"])
        elif result.date_diff_days is not None and result.date_diff_days != 0:
            self._badge.set_status(tr("Date fallback"), colors["status_info"])
        else:
            self._badge.set_status(tr("Exact"), colors["status_ok"])

        src_label = (
            tr("Esri Wayback")
            if result.source == "wayback"
            else (
                tr("Google Latest")
                if result.source == "google_default"
                else tr("Google Historical")
            )
        )
        self._lbl_source_v.setText(src_label)

        provider = (result.copyright or result.item_title or "").strip() or tr("Unknown")
        self._lbl_provider_v.setText(provider)

        got_z = result.got_level if result.got_level is not None else result.effective_zoom
        gsd_str = format_gsd(gsd_meters_at_lat(result.lat, got_z))
        if result.is_fallback_zoom and result.fallback_depth > 0:
            zoom_str = f"Z{got_z} | {gsd_str} (req Z{result.effective_zoom}, -{result.fallback_depth})"
        else:
            zoom_str = f"Z{got_z} | {gsd_str}"
        self._lbl_zoom_v.setText(zoom_str)

        self._populate_details(result)

    def prepare_filmstrip(
        self,
        generation: int,
        dates: list[tuple[str, str]] | list[tuple[str, str, str]],
        current_date_selector: str,
        current_item_source: str = "",
    ) -> None:
        """Populates filmstrip skeleton cards awaiting async `/api/filmstrip/tile` responses.

        Supports both 2-tuples `(selector, display_date)` (single-source) and 3-tuples
        `(selector, display_date, item_source)` (aggregated dual-source).
        """
        self._filmstrip_gen = generation
        self._clear_filmstrip()

        trimmed = list(reversed(dates[-_MAX_FILMSTRIP_ITEMS:]))
        if not trimmed:
            self._filmstrip_scroll.hide()
            self._filmstrip_empty.show()
            return

        self._filmstrip_empty.hide()
        self._filmstrip_scroll.show()

        has_3tuple = any(len(item) == 3 for item in trimmed)
        distinct_sources = {item[2] for item in trimmed if len(item) == 3 and item[2]}
        show_source_tag = has_3tuple and len(distinct_sources) > 1

        for item in trimmed:
            if len(item) == 3:
                sel, disp, item_src = item[0], item[1], item[2]
                card_key = f"{item_src}:{sel}"
            else:
                sel, disp = item[0], item[1]
                item_src = ""
                card_key = sel
            src_ok = (not item_src) or (not current_item_source) or (item_src == current_item_source)
            is_cur = src_ok and (sel == current_date_selector or disp == current_date_selector)
            card = _FilmstripCard(
                sel,
                disp,
                item_source=item_src,
                show_source_tag=show_source_tag,
                is_current=is_cur,
                parent=self._filmstrip_container,
            )
            card.clicked.connect(self._on_card_clicked)
            self._cards[card_key] = card
            self._filmstrip_layout.insertWidget(self._filmstrip_layout.count() - 1, card)

    def update_filmstrip_tile(self, generation: int, card_key: str, data: bytes) -> None:
        if generation != self._filmstrip_gen:
            return
        card = self._cards.get(card_key)
        if card is not None:
            card.set_image_bytes(data)

    def mark_filmstrip_failed(self, generation: int, card_key: str) -> None:
        if generation != self._filmstrip_gen:
            return
        card = self._cards.get(card_key)
        if card is not None:
            card.set_failed()

    def highlight_active_date(
        self, date_selector: str, display_date: str = "", item_source: str = ""
    ) -> None:
        for card in self._cards.values():
            src_ok = (not card.item_source) or (not item_source) or (card.item_source == item_source)
            card.set_current(
                src_ok
                and (
                    card.date_selector == date_selector
                    or (bool(display_date) and card.display_date == display_date)
                )
            )

    def _clear_filmstrip(self) -> None:
        self._cards.clear()
        while self._filmstrip_layout.count() > 1:
            item = self._filmstrip_layout.takeAt(0)
            w = item.widget() if item is not None else None
            if w is not None:
                w.deleteLater()

    def _on_card_clicked(self, date_selector: str, display_date: str, item_source: str) -> None:
        self.highlight_active_date(date_selector, display_date, item_source)
        self.dateSelected.emit(date_selector, display_date, item_source)

    # ------------------------------------------------------------------
    # Multi-zoom tile list & context actions
    # ------------------------------------------------------------------
    def _on_mz_toggled(self, expanded: bool) -> None:
        self._mz_toggle.setArrowType(ArrowType.DownArrow if expanded else ArrowType.RightArrow)
        self._mz_box.setVisible(expanded)

    def _rebuild_point_dates_table(self) -> None:
        self._mz_tree.blockSignals(True)
        self._mz_tree.clear()
        res = self._point_dates
        if res is None or not res.per_zoom:
            self._mz_tree.blockSignals(False)
            self._mz_tree.hide()
            self._mz_status.setText(tr("No multi-zoom tiles found at this point"))
            self._mz_status.show()
            return

        native_only = self._mz_native_only.isChecked()
        rows = [r for r in res.per_zoom if r.has_native_data] if native_only else list(res.per_zoom)
        if native_only and not rows:
            # Fallback to showing all queried zoom levels instead of an empty blank table
            rows = list(res.per_zoom)

        mono = monospace_font(QApplication.font(), -1)
        for row in rows:
            latest = row.latest_record
            if row.date_count > 0 and latest is not None:
                dates_str = tr("{count} ({date})", count=row.date_count, date=latest.date)
            else:
                dates_str = "0"

            if row.has_native_data:
                status_str = tr("Native")
            elif row.is_fallback:
                status_str = tr("Fallback")
            else:
                status_str = tr("Empty")

            tile_label = row.got_tile_id or row.tile_id or "--"
            parent_item = QTreeWidgetItem(
                [
                    f"Z{row.zoom}",
                    format_gsd(row.gsd_m),
                    dates_str,
                    status_str,
                    tile_label,
                ]
            )
            parent_item.setData(0, ItemDataRole.UserRole, (row, None))
            parent_item.setFont(0, mono)
            parent_item.setFont(1, mono)
            parent_item.setFont(4, mono)
            if row.dates:
                parent_item.setToolTip(2, ", ".join(reversed(row.dates[-8:])))

            # Child rows: each historical acquisition at this zoom level, sorted date descending
            is_dual_tree = res.source == "all"
            for rec in reversed(row.dated_tiles):
                provider_str = (rec.copyright or "").strip() or tr("Unknown")
                if rec.release_num is not None:
                    version_str = f"r{rec.release_num}"
                elif rec.epoch is not None:
                    version_str = tr("Epoch {epoch}", epoch=rec.epoch)
                else:
                    version_str = "--"
                if is_dual_tree:
                    rec_status = (
                        tr("Wayback") if rec.effective_source == "wayback" else tr("Google")
                    )
                else:
                    rec_status = tr("Historical")
                rec_tile_label = rec.tile_id or tile_label
                child_item = QTreeWidgetItem(
                    [
                        rec.date,
                        provider_str,
                        version_str,
                        rec_status,
                        rec_tile_label,
                    ]
                )
                child_item.setData(0, ItemDataRole.UserRole, (row, rec))
                child_item.setFont(0, mono)
                child_item.setFont(2, mono)
                child_item.setFont(4, mono)
                parent_item.addChild(child_item)

            self._mz_tree.addTopLevelItem(parent_item)

        self._mz_tree.blockSignals(False)
        self._mz_status.hide()
        self._mz_tree.show()

    def _extract_item_payload(
        self, item: QTreeWidgetItem | None
    ) -> tuple[PointZoomSummary, PointDateRecord | None] | None:
        if item is None:
            return None
        data = item.data(0, ItemDataRole.UserRole)
        if (
            isinstance(data, tuple)
            and len(data) == 2
            and isinstance(data[0], PointZoomSummary)
            and (data[1] is None or isinstance(data[1], PointDateRecord))
        ):
            return data[0], data[1]
        return None

    def _selected_mz_payload(self) -> tuple[PointZoomSummary, PointDateRecord | None] | None:
        items = self._mz_tree.selectedItems()
        if not items:
            return None
        return self._extract_item_payload(items[0])

    def _effective_bounds(
        self, row: PointZoomSummary, rec: PointDateRecord | None
    ) -> tuple[float, float, float, float] | None:
        if rec is not None and rec.tile_bounds is not None:
            return rec.tile_bounds
        return row.tile_bounds

    def _on_mz_selection_changed(self) -> None:
        payload = self._selected_mz_payload()
        if payload is not None:
            row, rec = payload
            bounds = self._effective_bounds(row, rec)
            if bounds is not None:
                self.previewTileBounds.emit(bounds)

    def _on_mz_item_double_clicked(self, item: QTreeWidgetItem, _col: int) -> None:
        payload = self._extract_item_payload(item)
        if payload is None:
            return
        row, rec = payload
        bounds = self._effective_bounds(row, rec)
        if bounds is None:
            return
        target_rec = rec if rec is not None else row.latest_record
        sel = target_rec.selector if target_rec is not None else ""
        disp = target_rec.date if target_rec is not None else ""
        item_src = target_rec.effective_source if target_rec is not None else ""
        self.zoomToTileRequested.emit(bounds, sel, disp, item_src)

    def _show_mz_context_menu(self, pos: QPoint) -> None:
        item = self._mz_tree.itemAt(pos)
        if item is not None:
            self._mz_tree.setCurrentItem(item)
        payload = self._selected_mz_payload()
        if payload is None:
            return
        row, rec = payload

        source = self._point_dates.source if self._point_dates is not None else "google"
        bounds = self._effective_bounds(row, rec)
        target_rec = rec if rec is not None else row.latest_record
        sel = target_rec.selector if target_rec is not None else ""
        disp = target_rec.date if target_rec is not None else ""
        item_src = target_rec.effective_source if target_rec is not None else ""

        menu = QMenu(self._mz_tree)

        zoom_act = QAction(
            load_icon(theme_names=("mActionZoomToLayer.svg", "mActionZoomIn.svg")),
            tr("Zoom to tile"),
            menu,
        )
        zoom_act.setEnabled(bounds is not None)
        zoom_act.triggered.connect(
            lambda: self.zoomToTileRequested.emit(bounds, "", "", "")
        )
        menu.addAction(zoom_act)

        pan_act = QAction(
            load_icon(theme_names=("mActionPan.svg",)),
            tr("Pan to tile"),
            menu,
        )
        pan_act.setEnabled(bounds is not None)
        pan_act.triggered.connect(lambda: self.panToTileRequested.emit(bounds))
        menu.addAction(pan_act)

        menu.addSeparator()

        lock_label = (
            tr("Switch to {date} and lock Z{z}", date=disp, z=row.zoom)
            if disp
            else tr("Lock zoom to Z{z}", z=row.zoom)
        )
        switch_lock_act = QAction(
            load_icon("gehi_zoom_lock.svg"),
            lock_label,
            menu,
        )
        switch_lock_act.triggered.connect(
            lambda: self.switchDateAndLockRequested.emit(sel, disp, row.zoom, bounds, item_src)
        )
        menu.addAction(switch_lock_act)

        switch_only_act = QAction(
            load_icon("gehi_main.svg"),
            tr("Switch to {date} only", date=disp) if disp else tr("Switch to date only"),
            menu,
        )
        switch_only_act.setEnabled(bool(sel))
        switch_only_act.triggered.connect(lambda: self.dateSelected.emit(sel, disp, item_src))
        menu.addAction(switch_only_act)

        menu.addSeparator()

        copy_act = QAction(
            load_icon(theme_names=("mActionEditCopy.svg",)),
            tr("Copy tile metadata"),
            menu,
        )
        copy_act.triggered.connect(lambda: self._copy_mz_row(row, source, record=rec))
        menu.addAction(copy_act)

        exec_menu(menu, self._mz_tree.viewport().mapToGlobal(pos))

    def _copy_mz_row(
        self,
        row: PointZoomSummary,
        source: str,
        *,
        record: PointDateRecord | None = None,
    ) -> None:
        cb = QApplication.clipboard()
        if cb is not None:
            cb.setText(format_tile_metadata_clipboard(row, source, record=record))

    # ------------------------------------------------------------------
    # Technical details
    # ------------------------------------------------------------------
    def _on_details_toggled(self, expanded: bool) -> None:
        self._details_toggle.setArrowType(ArrowType.DownArrow if expanded else ArrowType.RightArrow)
        self._details_box.setVisible(expanded)

    def _populate_details(self, result: IdentifyResult) -> None:
        while self._details_grid.count() > 0:
            item = self._details_grid.takeAt(0)
            w = item.widget() if item is not None else None
            if w is not None:
                w.deleteLater()

        rows: list[tuple[str, str]] = []
        if result.target_tile_id:
            rows.append((tr("Target tile"), result.target_tile_id))
        if result.got_tile_id:
            rows.append((tr("Resolved tile"), result.got_tile_id))
        if result.epoch is not None:
            rows.append((tr("Epoch"), str(result.epoch)))
        if result.provider_id is not None:
            rows.append((tr("Provider ID"), str(result.provider_id)))
        if result.release_num is not None:
            rows.append((tr("Release"), f"r{result.release_num}"))
        if result.date_diff_days is not None:
            rows.append((tr("Date diff"), tr("{days} d", days=result.date_diff_days)))
        if result.tile_bounds is not None:
            w, s, e, n = result.tile_bounds
            rows.append((tr("Tile bounds"), f"{w:.6f}, {s:.6f}, {e:.6f}, {n:.6f}"))

        mono = monospace_font(QApplication.font(), -1)
        for idx, (label, val) in enumerate(rows):
            k_lbl = QLabel(label, self._details_box)
            v_lbl = QLabel(val, self._details_box)
            v_lbl.setFont(mono)
            v_lbl.setWordWrap(True)
            v_lbl.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
            self._details_grid.addWidget(k_lbl, idx, 0, Align.Top | Align.Left)
            self._details_grid.addWidget(v_lbl, idx, 1, Align.Top | Align.Left)
        self._details_grid.setColumnStretch(1, 1)

    def _copy_technical_details(self) -> None:
        if self._result is None:
            return
        r = self._result
        lines = [
            f"source: {r.source}",
            f"date: {r.actual_date or 'none'}",
            f"target_tile_id: {r.target_tile_id}",
            f"got_tile_id: {r.got_tile_id or 'none'}",
            f"got_level: {r.got_level}",
            f"epoch: {r.epoch}",
            f"provider_id: {r.provider_id}",
            f"copyright: {r.copyright or ''}",
        ]
        if r.release_num is not None:
            lines.append(f"release_num: {r.release_num}")
        if r.tile_bounds is not None:
            w, s, e, n = r.tile_bounds
            lines.append(f"tile_bounds: {w:.6f},{s:.6f},{e:.6f},{n:.6f}")
        cb = QApplication.clipboard()
        if cb is not None:
            cb.setText("\n".join(lines))
        self._copy_btn.setToolTip(tr("Copied"))

    def changeEvent(self, event: Any) -> None:  # noqa: N802
        super().changeEvent(event)
        if not self._applying_theme and event.type() in (
            EventType.PaletteChange,
            EventType.ApplicationPaletteChange,
        ):
            self._apply_theme()

    def _apply_theme(self) -> None:
        if self._applying_theme:
            return
        self._applying_theme = True
        try:
            colors = derive_hud_colors(QApplication.palette())
            muted = rgba_css(colors["muted_text"])
            self._hint_label.setStyleSheet(f"QLabel {{ color: {muted}; }}")
            self._filmstrip_empty.setStyleSheet(f"QLabel {{ color: {muted}; }}")
            self._mz_status.setStyleSheet(f"QLabel {{ color: {muted}; }}")
            for k_lbl in (self._lbl_source_k, self._lbl_provider_k, self._lbl_zoom_k):
                k_lbl.setStyleSheet(f"QLabel {{ color: {muted}; }}")
            for card in self._cards.values():
                card.apply_theme()
            if self._result is not None:
                self.set_result(self._result)
        finally:
            self._applying_theme = False
