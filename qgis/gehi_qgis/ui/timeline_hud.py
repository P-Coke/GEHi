"""Layer 0 floating/dockable timeline HUD with Plan A forward desktop timeline & edge-follow window.

Strict QGIS-native UI rules enforced:
- Zero Emoji or decorative Unicode glyphs in any text, label, menu, or tooltip.
- All action buttons are icon-only (`ToolButtonIconOnly`, `autoRaise=True`); only data-state
  controls (source selector, date pill, zoom-lock pill) show minimal text.
- All colors are derived dynamically from `QPalette` for Light / Blend of Gray / Night Mapping.
- Zero `QGraphicsOpacityEffect` (uses native CSS `rgba()` background alpha for crisp HiDPI rendering).
"""

from __future__ import annotations

from collections import OrderedDict
from datetime import date as py_date
from typing import Any

from qgis.PyQt.QtCore import (
    QPoint,
    QPointF,
    QRect,
    QRectF,
    QSettings,
    QSize,
    QTimer,
    QVariantAnimation,
    pyqtSignal,
)
from qgis.PyQt.QtGui import (
    QColor,
    QFontMetrics,
    QLinearGradient,
    QPainter,
    QPen,
    QPolygonF,
)
from qgis.PyQt.QtWidgets import (
    QApplication,
    QComboBox,
    QFrame,
    QHBoxLayout,
    QMenu,
    QToolButton,
    QWidget,
)

from ..compat import (
    Align,
    ComboSizeAdjustPolicy,
    ContextMenuPolicy,
    CursorShape,
    EasingCurveType,
    EventType,
    FocusPolicy,
    FrameShape,
    ItemDataRole,
    Key,
    KeyboardModifier,
    MouseButton,
    PenStyle,
    QAction,
    RenderHint,
    SizePolicy,
    ToolButtonPopupMode,
    ToolButtonStyle,
    WidgetAttribute,
    derive_hud_colors,
    event_global_pos,
    event_pos,
    exec_menu,
    load_icon,
    make_size_policy,
    monospace_font,
    rgba_css,
)
from ..core.state import (
    ZOOM_LOCK_MAX_DELTA,
    DateEntry,
    PluginState,
    format_gsd,
    gsd_meters_at_lat,
)
from ..i18n import get_language_mode, tr

_HUD_MARGIN = 12
_RESIZE_EDGE_PX = 8
_DRAG_COMMIT_PAUSE_MS = 180
_STEP_COALESCE_MS = 120
_SNAP_ANIM_MS = 140
_EDGE_PAN_INTERVAL_MS = 30
_EDGE_FOLLOW_MARGIN = 0.15
_VIGNETTE_WIDTH_PX = 18
_GLOBAL_BAR_HIT_PX = 8
_FLOATING_IDLE_ALPHA = 224
_FLOATING_ACTIVE_ALPHA = 248

DIAL_WINDOW_MODES: tuple[str, ...] = (
    "count:7",
    "count:11",
    "count:17",
    "span:2y",
    "span:5y",
    "span:10y",
    "span:all",
)
DEFAULT_DIAL_WINDOW_MODE: str = "count:11"
DIAL_COVERAGE_OPTIONS: tuple[int, ...] = (0, 30, 70)


def _date_to_ordinal(iso_str: str) -> int | None:
    try:
        parts = iso_str.split("-")
        if len(parts) == 3:
            return py_date(int(parts[0]), int(parts[1]), int(parts[2])).toordinal()
    except Exception:
        return None
    return None


def _entry_year(entry: DateEntry) -> int | None:
    yr = entry.date[:4]
    if len(yr) == 4 and yr.isdigit():
        return int(yr)
    return None


def compute_tick_positions(entries: list[DateEntry], left_x: float, right_x: float) -> list[float]:
    """Maps chronological `DateEntry` items onto horizontal pixel positions `[left_x, right_x]`."""
    n = len(entries)
    if n == 0:
        return []
    span = max(1.0, right_x - left_x)
    if n == 1:
        return [left_x + 0.5 * span]

    ordinals = [_date_to_ordinal(e.date) for e in entries]
    valid = [o for o in ordinals if o is not None]
    if len(valid) == n:
        lo = min(valid)
        hi = max(valid)
        if hi > lo:
            return [left_x + ((o - lo) / float(hi - lo)) * span for o in valid]
    return [left_x + (i / float(n - 1)) * span for i in range(n)]


def compute_dial_window(
    current_pos: float,
    total_min: float,
    total_max: float,
    window_span: float,
) -> tuple[float, float, float]:
    """Computes a centered 3-segment viewport `(win_start, win_end, cursor_frac)`."""
    if total_max <= total_min:
        return total_min, total_max, 0.5
    t = max(total_min, min(total_max, float(current_pos)))
    total_span = total_max - total_min
    if window_span <= 0.0 or window_span >= total_span:
        frac = (t - total_min) / total_span
        return total_min, total_max, max(0.0, min(1.0, frac))

    max_start = max(total_min, total_max - window_span)
    win_start = max(total_min, min(max_start, t - 0.5 * window_span))
    win_end = win_start + window_span
    cursor_frac = (t - win_start) / window_span
    return win_start, win_end, max(0.0, min(1.0, cursor_frac))


def compute_edge_follow_window(
    current_pos: float,
    prev_win_start: float,
    total_min: float,
    total_max: float,
    window_span: float,
    edge_margin: float = _EDGE_FOLLOW_MARGIN,
) -> tuple[float, float, float]:
    """Plan A edge-follow viewport: cursor moves freely inside the middle 70% of the track;
    when approaching either `edge_margin` (~15%) edge, the visible window smoothly follows.
    """
    if total_max <= total_min:
        return total_min, total_max, 0.5
    t = max(total_min, min(total_max, float(current_pos)))
    total_span = total_max - total_min
    if window_span <= 0.0 or window_span >= total_span:
        frac = (t - total_min) / total_span
        return total_min, total_max, max(0.0, min(1.0, frac))

    max_start = max(total_min, total_max - window_span)
    win_start = max(total_min, min(max_start, float(prev_win_start)))
    margin = max(0.0, min(0.45, float(edge_margin))) * window_span

    if t < win_start + margin:
        win_start = max(total_min, t - margin)
    elif t > win_start + window_span - margin:
        win_start = min(max_start, t - (window_span - margin))

    win_end = win_start + window_span
    cursor_frac = (t - win_start) / window_span
    return win_start, win_end, max(0.0, min(1.0, cursor_frac))


def step_dial_window_mode(current_mode: str, *, zoom_in: bool) -> str:
    """Steps timeline density mode for `Ctrl + Wheel` zooming (`zoom_in=True` narrows window)."""
    try:
        idx = DIAL_WINDOW_MODES.index(current_mode)
    except ValueError:
        idx = DIAL_WINDOW_MODES.index(DEFAULT_DIAL_WINDOW_MODE)
    next_idx = max(0, idx - 1) if zoom_in else min(len(DIAL_WINDOW_MODES) - 1, idx + 1)
    return DIAL_WINDOW_MODES[next_idx]


def compute_floating_hud_width(
    viewport_width: int,
    saved_width: int | None = None,
    min_hint_width: int = 680,
) -> int:
    """Computes wide default floating HUD width (~62% of viewport, clamped to 860..1120px)."""
    max_w = max(480, int(viewport_width) - 2 * _HUD_MARGIN)
    min_w = min(max_w, max(640, int(min_hint_width)))
    if saved_width is not None and saved_width > 0:
        return max(min_w, min(max_w, int(saved_width)))
    desired = max(860, min(1120, int(round(viewport_width * 0.62))))
    return max(min_w, min(max_w, desired))


def filter_date_entries(
    entries: list[DateEntry],
    *,
    min_coverage_pct: int = 0,
    year_min: int = 0,
    year_max: int = 0,
) -> list[DateEntry]:
    """Filters timeline entries by minimum coverage percentage and inclusive year range."""
    out: list[DateEntry] = []
    for entry in entries:
        if min_coverage_pct > 0 and entry.coverage_pct < min_coverage_pct:
            continue
        yr = _entry_year(entry)
        if year_min > 0 and (yr is None or yr < year_min):
            continue
        if year_max > 0 and (yr is None or yr > year_max):
            continue
        out.append(entry)
    return out


def group_entries_by_year_span(
    entries: list[DateEntry], span_years: int = 5
) -> list[tuple[str, list[DateEntry]]]:
    """Groups `DateEntry` items into descending N-year buckets (default 5-year, e.g. `2020-2024`)."""
    span = max(1, int(span_years))
    buckets: OrderedDict[str, list[DateEntry]] = OrderedDict()
    for entry in reversed(entries):
        yr_str = entry.date[:4] if len(entry.date) >= 4 and entry.date[:4].isdigit() else ""
        if yr_str:
            yr = int(yr_str)
            if span == 1:
                key = yr_str
            else:
                start = (yr // span) * span
                key = f"{start}-{start + span - 1}"
        else:
            key = "----"
        buckets.setdefault(key, []).append(entry)
    return list(buckets.items())


def group_entries_by_year(entries: list[DateEntry]) -> list[tuple[str, list[DateEntry]]]:
    """Groups `DateEntry` items by 4-digit year descending, with dates descending inside each year."""
    return group_entries_by_year_span(entries, span_years=1)


class PrecisionDateDial(QWidget):
    """Plan A forward desktop timeline track with edge-follow window, global bar, and inline readout."""

    datePreviewed = pyqtSignal(str, str, str)  # (selector, display_date, item_source)
    hoverCleared = pyqtSignal()  # emitted when hover ends so date pill restores active date
    dateCommitted = pyqtSignal(str, str, str)  # (selector, display_date, item_source)
    filterSettingsChanged = pyqtSignal()

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        settings = QSettings()
        saved_mode = str(
            settings.value("gehi/dial_window_mode", DEFAULT_DIAL_WINDOW_MODE)
            or DEFAULT_DIAL_WINDOW_MODE
        )
        self._window_mode: str = (
            saved_mode if saved_mode in DIAL_WINDOW_MODES else DEFAULT_DIAL_WINDOW_MODE
        )
        try:
            self._min_coverage: int = int(settings.value("gehi/dial_min_coverage", 0))
        except Exception:
            self._min_coverage = 0
        if self._min_coverage not in DIAL_COVERAGE_OPTIONS:
            self._min_coverage = 0
        try:
            self._year_min: int = int(settings.value("gehi/dial_year_min", 0))
        except Exception:
            self._year_min = 0
        try:
            self._year_max: int = int(settings.value("gehi/dial_year_max", 0))
        except Exception:
            self._year_max = 0

        self._raw_entries: list[DateEntry] = []
        self._entries: list[DateEntry] = []
        self._coords: list[float] = []
        self._selected_index: int = -1
        self._hover_index: int = -1
        self._dial_pos: float = 0.0
        self._win_start: float = 0.0
        self._current_selector: str = "latest"
        self._current_item_source: str = ""
        self._dual_source_mode: bool = False

        self._dragging: bool = False
        self._dragging_global_bar: bool = False
        self._drag_last_x: float = 0.0
        self._drag_committed_index: int = -1

        self._loading: bool = False
        self._empty_text: str = ""
        self._notice_text: str = ""

        self.setMouseTracking(True)
        self.setFocusPolicy(FocusPolicy.ClickFocus)
        self.setContextMenuPolicy(ContextMenuPolicy.CustomContextMenu)
        self.customContextMenuRequested.connect(self._show_dial_context_menu)
        self.setMinimumWidth(120)
        self.sync_font_metrics()
        self.setSizePolicy(make_size_policy(SizePolicy.Expanding, SizePolicy.Fixed))

        self._pause_timer = QTimer(self)
        self._pause_timer.setSingleShot(True)
        self._pause_timer.setInterval(_DRAG_COMMIT_PAUSE_MS)
        self._pause_timer.timeout.connect(self._on_drag_pause_commit)

        self._edge_pan_timer = QTimer(self)
        self._edge_pan_timer.setInterval(_EDGE_PAN_INTERVAL_MS)
        self._edge_pan_timer.timeout.connect(self._on_edge_pan_tick)

        self._snap_anim = QVariantAnimation(self)
        self._snap_anim.setDuration(_SNAP_ANIM_MS)
        self._snap_anim.setEasingCurve(EasingCurveType.OutCubic)
        self._snap_anim.valueChanged.connect(self._on_snap_anim_value)

    def minimumSizeHint(self) -> QSize:  # noqa: N802
        return QSize(120, self.height())

    def sizeHint(self) -> QSize:  # noqa: N802
        return QSize(360, self.height())

    def sync_font_metrics(self) -> None:
        """Adapts dial height dynamically to current system font / Windows HiDPI scaling."""
        fm_h = QFontMetrics(QApplication.font()).height()
        self.setFixedHeight(max(38, fm_h + 24))

    # ------------------------------------------------------------------
    # Public configuration & data setters
    # ------------------------------------------------------------------
    @property
    def window_mode(self) -> str:
        return self._window_mode

    @property
    def min_coverage(self) -> int:
        return self._min_coverage

    @property
    def year_min(self) -> int:
        return self._year_min

    @property
    def year_max(self) -> int:
        return self._year_max

    def available_years(self) -> list[int]:
        return sorted({y for e in self._raw_entries if (y := _entry_year(e)) is not None})

    def set_window_mode(self, mode: str) -> None:
        if mode not in DIAL_WINDOW_MODES or mode == self._window_mode:
            return
        self._window_mode = mode
        QSettings().setValue("gehi/dial_window_mode", mode)
        self._rebuild_coords(snap_to_selected=True, center_window=True)
        self.filterSettingsChanged.emit()
        self.update()

    def set_min_coverage(self, pct: int) -> None:
        val = pct if pct in DIAL_COVERAGE_OPTIONS else 0
        if val == self._min_coverage:
            return
        self._min_coverage = val
        QSettings().setValue("gehi/dial_min_coverage", val)
        self._apply_filters(self._current_selector)
        self.filterSettingsChanged.emit()

    def set_year_range(self, year_min: int, year_max: int) -> None:
        if year_min > 0 and year_max > 0 and year_min > year_max:
            year_min, year_max = year_max, year_min
        if year_min == self._year_min and year_max == self._year_max:
            return
        self._year_min = max(0, int(year_min))
        self._year_max = max(0, int(year_max))
        settings = QSettings()
        settings.setValue("gehi/dial_year_min", self._year_min)
        settings.setValue("gehi/dial_year_max", self._year_max)
        self._apply_filters(self._current_selector)
        self.filterSettingsChanged.emit()

    def reset_filters(self) -> None:
        self._min_coverage = 0
        self._year_min = 0
        self._year_max = 0
        settings = QSettings()
        settings.setValue("gehi/dial_min_coverage", 0)
        settings.setValue("gehi/dial_year_min", 0)
        settings.setValue("gehi/dial_year_max", 0)
        self._apply_filters(self._current_selector)
        self.filterSettingsChanged.emit()

    def filtered_entries(self) -> list[DateEntry]:
        return list(self._entries)

    def set_dual_source_mode(self, enabled: bool) -> None:
        if self._dual_source_mode != enabled:
            self._dual_source_mode = enabled
            self.update()

    def set_entries(
        self,
        entries: list[DateEntry],
        current_selector: str,
        *,
        current_item_source: str = "",
    ) -> None:
        self._raw_entries = list(entries)
        self._current_selector = current_selector
        self._current_item_source = current_item_source
        self._apply_filters(current_selector)

    def _apply_filters(self, current_selector: str) -> None:
        self._entries = filter_date_entries(
            self._raw_entries,
            min_coverage_pct=self._min_coverage,
            year_min=self._year_min,
            year_max=self._year_max,
        )
        self._hover_index = -1
        self._selected_index = self._find_index_for_selector(
            current_selector, self._current_item_source
        )
        self._rebuild_coords(snap_to_selected=True, center_window=True)
        self.update()

    def set_selected_selector(
        self,
        selector: str,
        *,
        animate: bool = False,
        item_source: str = "",
    ) -> None:
        self._current_selector = selector
        if item_source:
            self._current_item_source = item_source
        idx = self._find_index_for_selector(selector, self._current_item_source)
        if idx != self._selected_index:
            self._selected_index = idx
            if 0 <= idx < len(self._coords):
                if animate:
                    self._animate_to_pos(self._coords[idx])
                else:
                    self._snap_anim.stop()
                    self._set_dial_pos(self._coords[idx])
            self.update()

    def set_loading(self, loading: bool) -> None:
        if self._loading != loading:
            self._loading = loading
            self.update()

    def set_empty_text(self, text: str) -> None:
        self._empty_text = text
        self.update()

    def set_notice_text(self, text: str) -> None:
        if self._notice_text != text:
            self._notice_text = text
            self.update()

    def selected_index(self) -> int:
        return self._selected_index

    def entry_count(self) -> int:
        return len(self._entries)

    def entry_at(self, idx: int) -> DateEntry | None:
        if 0 <= idx < len(self._entries):
            return self._entries[idx]
        return None

    # ------------------------------------------------------------------
    # Coordinate mapping & Plan A edge-follow window geometry
    # ------------------------------------------------------------------
    def _is_span_mode(self) -> bool:
        return self._window_mode.startswith("span:")

    def _rebuild_coords(self, *, snap_to_selected: bool, center_window: bool = False) -> None:
        n = len(self._entries)
        if n == 0:
            self._coords = []
            self._dial_pos = 0.0
            self._win_start = 0.0
            return
        if self._is_span_mode():
            ords = [_date_to_ordinal(e.date) for e in self._entries]
            if all(o is not None for o in ords):
                self._coords = [float(o) for o in ords if o is not None]
            else:
                self._coords = [float(i) for i in range(n)]
        else:
            self._coords = [float(i) for i in range(n)]

        if snap_to_selected and 0 <= self._selected_index < len(self._coords):
            self._snap_anim.stop()
            self._dial_pos = self._coords[self._selected_index]
        elif self._coords:
            self._dial_pos = max(self._coords[0], min(self._coords[-1], self._dial_pos))

        if center_window:
            ws, _, _ = compute_dial_window(
                self._dial_pos, self._coords[0], self._coords[-1], self._window_span_value()
            )
            self._win_start = ws
        else:
            ws, _, _ = compute_edge_follow_window(
                self._dial_pos,
                self._win_start,
                self._coords[0],
                self._coords[-1],
                self._window_span_value(),
            )
            self._win_start = ws

    def _set_dial_pos(self, pos: float, *, center_window: bool = False) -> None:
        if not self._coords:
            return
        self._dial_pos = max(self._coords[0], min(self._coords[-1], float(pos)))
        if center_window:
            ws, _, _ = compute_dial_window(
                self._dial_pos, self._coords[0], self._coords[-1], self._window_span_value()
            )
        else:
            ws, _, _ = compute_edge_follow_window(
                self._dial_pos,
                self._win_start,
                self._coords[0],
                self._coords[-1],
                self._window_span_value(),
            )
        self._win_start = ws

    def _window_span_value(self) -> float:
        if not self._coords:
            return 1.0
        total_span = self._coords[-1] - self._coords[0]
        if self._window_mode == "count:7":
            return 6.0
        if self._window_mode == "count:11":
            return 10.0
        if self._window_mode == "count:17":
            return 16.0
        if self._window_mode == "span:2y":
            return 2.0 * 365.25
        if self._window_mode == "span:5y":
            return 5.0 * 365.25
        if self._window_mode == "span:10y":
            return 10.0 * 365.25
        return max(1.0, total_span)

    def _inner_bounds(self) -> tuple[float, float]:
        pad = 14.0
        return pad, max(pad + 1.0, float(self.width()) - pad)

    def _current_window(self) -> tuple[float, float, float]:
        if not self._coords:
            return 0.0, 1.0, 0.5
        return compute_edge_follow_window(
            self._dial_pos,
            self._win_start,
            self._coords[0],
            self._coords[-1],
            self._window_span_value(),
        )

    def _coord_to_x(self, coord: float, win_start: float, win_end: float) -> float:
        left_x, right_x = self._inner_bounds()
        span_px = max(1.0, right_x - left_x)
        if win_end <= win_start:
            return left_x + 0.5 * span_px
        frac = (coord - win_start) / (win_end - win_start)
        return left_x + frac * span_px

    def _x_to_coord(self, x: float, win_start: float, win_end: float) -> float:
        left_x, right_x = self._inner_bounds()
        span_px = max(1.0, right_x - left_x)
        if win_end <= win_start:
            return win_start
        frac = max(0.0, min(1.0, (x - left_x) / span_px))
        return win_start + frac * (win_end - win_start)

    def _x_to_global_coord(self, x: float) -> float:
        if not self._coords:
            return 0.0
        bar_w = max(1.0, float(self.width() - 4))
        frac = max(0.0, min(1.0, (x - 2.0) / bar_w))
        return self._coords[0] + frac * (self._coords[-1] - self._coords[0])

    def _nearest_index_to_coord(self, target_coord: float) -> int:
        if not self._coords:
            return -1
        best_i = 0
        best_d = abs(self._coords[0] - target_coord)
        for i in range(1, len(self._coords)):
            d = abs(self._coords[i] - target_coord)
            if d < best_d:
                best_d = d
                best_i = i
        return best_i

    def _nearest_index_at_x(self, x: float) -> int:
        if not self._coords:
            return -1
        win_start, win_end, _ = self._current_window()
        target = self._x_to_coord(x, win_start, win_end)
        return self._nearest_index_to_coord(target)

    def _find_index_for_selector(self, selector: str, preferred_source: str = "") -> int:
        if not self._entries:
            return -1
        if not selector or selector == "latest":
            return len(self._entries) - 1
        if preferred_source:
            for i, entry in enumerate(self._entries):
                if entry.source == preferred_source and (
                    entry.selector == selector or entry.display_date == selector
                ):
                    return i
        for i, entry in enumerate(self._entries):
            if entry.selector == selector or entry.display_date == selector:
                return i
        target_ord = _date_to_ordinal(selector)
        if target_ord is not None:
            best = -1
            for i, entry in enumerate(self._entries):
                e_ord = _date_to_ordinal(entry.date)
                if e_ord is not None and e_ord <= target_ord:
                    best = i
            if best >= 0:
                return best
        return len(self._entries) - 1

    def _animate_to_pos(self, target_pos: float) -> None:
        self._snap_anim.stop()
        if abs(target_pos - self._dial_pos) < 1e-4:
            self._set_dial_pos(target_pos)
            self.update()
            return
        self._snap_anim.setStartValue(float(self._dial_pos))
        self._snap_anim.setEndValue(float(target_pos))
        self._snap_anim.start()

    def _on_snap_anim_value(self, value: Any) -> None:
        try:
            self._set_dial_pos(float(value))
        except Exception:
            return
        self.update()

    def _format_inline_badge(self, entry: DateEntry) -> str:
        tag = ""
        if self._dual_source_mode:
            tag = " [E]" if entry.source == "wayback" else " [G]"
        if entry.source == "wayback" and entry.release_num is not None:
            return f"{entry.display_date}{tag} {entry.coverage_pct}% r{entry.release_num}"
        return f"{entry.display_date}{tag} {entry.coverage_pct}%"

    # ------------------------------------------------------------------
    # Context menu for dial viewport & filter configuration
    # ------------------------------------------------------------------
    def populate_settings_menu(self, menu: QMenu) -> None:
        """Populates dial window & filter actions on either dial context menu or HUD settings menu."""
        win_menu = menu.addMenu(tr("Dial window"))
        win_items = (
            ("count:7", tr("7 dates")),
            ("count:11", tr("11 dates")),
            ("count:17", tr("17 dates")),
            ("span:2y", tr("2 years")),
            ("span:5y", tr("5 years")),
            ("span:10y", tr("10 years")),
            ("span:all", tr("All dates")),
        )
        for idx, (mode_id, label) in enumerate(win_items):
            if idx == 3:
                win_menu.addSeparator()
            act = QAction(label, win_menu)
            act.setCheckable(True)
            act.setChecked(self._window_mode == mode_id)
            act.triggered.connect(lambda _c=False, m=mode_id: self.set_window_mode(m))
            win_menu.addAction(act)

        cov_menu = menu.addMenu(tr("Minimum coverage"))
        cov_items = (
            (0, tr("All coverage")),
            (30, tr(">= 30%")),
            (70, tr(">= 70%")),
        )
        for pct, label in cov_items:
            act = QAction(label, cov_menu)
            act.setCheckable(True)
            act.setChecked(self._min_coverage == pct)
            act.triggered.connect(lambda _c=False, p=pct: self.set_min_coverage(p))
            cov_menu.addAction(act)

        yr_menu = menu.addMenu(tr("Year range"))
        all_yr_act = QAction(tr("All years"), yr_menu)
        all_yr_act.setCheckable(True)
        all_yr_act.setChecked(self._year_min == 0 and self._year_max == 0)
        all_yr_act.triggered.connect(lambda: self.set_year_range(0, 0))
        yr_menu.addAction(all_yr_act)

        years = self.available_years()
        if years:
            latest_yr = years[-1]
            yr_menu.addSeparator()
            for span_yrs, label in (
                (3, tr("Recent 3 years")),
                (5, tr("Recent 5 years")),
                (10, tr("Recent 10 years")),
            ):
                start_yr = max(years[0], latest_yr - span_yrs + 1)
                act = QAction(label, yr_menu)
                act.setCheckable(True)
                act.setChecked(self._year_min == start_yr and self._year_max == latest_yr)
                act.triggered.connect(
                    lambda _c=False, y0=start_yr, y1=latest_yr: self.set_year_range(y0, y1)
                )
                yr_menu.addAction(act)

            yr_menu.addSeparator()
            from_menu = yr_menu.addMenu(tr("From year"))
            to_menu = yr_menu.addMenu(tr("To year"))
            for y in reversed(years):
                f_act = QAction(str(y), from_menu)
                f_act.setCheckable(True)
                f_act.setChecked(self._year_min == y)
                f_act.triggered.connect(
                    lambda _c=False, yr=y: self.set_year_range(yr, self._year_max)
                )
                from_menu.addAction(f_act)

                t_act = QAction(str(y), to_menu)
                t_act.setCheckable(True)
                t_act.setChecked(self._year_max == y)
                t_act.triggered.connect(
                    lambda _c=False, yr=y: self.set_year_range(self._year_min, yr)
                )
                to_menu.addAction(t_act)

        if self._min_coverage > 0 or self._year_min > 0 or self._year_max > 0:
            menu.addSeparator()
            reset_act = QAction(tr("Reset dial filters"), menu)
            reset_act.triggered.connect(self.reset_filters)
            menu.addAction(reset_act)

    def _show_dial_context_menu(self, pos: QPoint) -> None:
        menu = QMenu(self)
        self.populate_settings_menu(menu)
        exec_menu(menu, self.mapToGlobal(pos))

    # ------------------------------------------------------------------
    # Plan A forward mouse, global bar, wheel & Ctrl+Wheel interactions
    # ------------------------------------------------------------------
    def _is_in_global_bar(self, y: float) -> bool:
        return y >= float(self.height() - _GLOBAL_BAR_HIT_PX)

    def _apply_forward_scrub(self, x: float, *, from_global_bar: bool) -> None:
        if not self._coords:
            return
        if from_global_bar:
            target = self._x_to_global_coord(x)
            self._set_dial_pos(target, center_window=True)
        else:
            win_start, win_end, _ = self._current_window()
            target = self._x_to_coord(x, win_start, win_end)
            self._set_dial_pos(target, center_window=False)

        idx = self._nearest_index_to_coord(self._dial_pos)
        if 0 <= idx < len(self._entries):
            if idx != self._selected_index:
                self._selected_index = idx
                self._hover_index = idx
                entry = self._entries[idx]
                self.datePreviewed.emit(entry.selector, entry.display_date, entry.source)
                self._pause_timer.start()
            else:
                self._hover_index = idx
        self.update()

    def _on_edge_pan_tick(self) -> None:
        if not self._dragging or self._dragging_global_bar or not self._coords:
            self._edge_pan_timer.stop()
            return
        left_x, right_x = self._inner_bounds()
        span_px = max(1.0, right_x - left_x)
        frac = (self._drag_last_x - left_x) / span_px
        win_span = self._window_span_value()
        total_span = self._coords[-1] - self._coords[0]
        if win_span >= total_span:
            return

        step_rate = 0.0
        if frac < _EDGE_FOLLOW_MARGIN:
            intensity = min(1.0, (_EDGE_FOLLOW_MARGIN - frac) / _EDGE_FOLLOW_MARGIN)
            step_rate = -(0.02 + 0.06 * intensity)
        elif frac > 1.0 - _EDGE_FOLLOW_MARGIN:
            intensity = min(1.0, (frac - (1.0 - _EDGE_FOLLOW_MARGIN)) / _EDGE_FOLLOW_MARGIN)
            step_rate = 0.02 + 0.06 * intensity

        if step_rate == 0.0:
            return

        new_pos = max(
            self._coords[0],
            min(self._coords[-1], self._dial_pos + step_rate * win_span),
        )
        if abs(new_pos - self._dial_pos) < 1e-6:
            return
        self._set_dial_pos(new_pos, center_window=False)
        idx = self._nearest_index_to_coord(self._dial_pos)
        if 0 <= idx < len(self._entries) and idx != self._selected_index:
            self._selected_index = idx
            self._hover_index = idx
            entry = self._entries[idx]
            self.datePreviewed.emit(entry.selector, entry.display_date, entry.source)
            self._pause_timer.start()
        self.update()

    def mousePressEvent(self, event: Any) -> None:  # noqa: N802
        if event.button() != MouseButton.LeftButton or not self._entries:
            return
        pt = event_pos(event)
        px = float(pt.x())
        py = float(pt.y())
        self._snap_anim.stop()
        self._dragging = True
        self._dragging_global_bar = self._is_in_global_bar(py)
        self._drag_last_x = px
        self._drag_committed_index = -1
        self.setCursor(CursorShape.PointingHand)
        self._apply_forward_scrub(px, from_global_bar=self._dragging_global_bar)
        if not self._dragging_global_bar:
            self._edge_pan_timer.start()
        event.accept()

    def mouseMoveEvent(self, event: Any) -> None:  # noqa: N802
        if not self._entries:
            return
        pt = event_pos(event)
        px = float(pt.x())
        py = float(pt.y())
        self._drag_last_x = px

        if self._dragging:
            self._apply_forward_scrub(px, from_global_bar=self._dragging_global_bar)
            event.accept()
            return

        self.setCursor(CursorShape.PointingHand)
        if self._is_in_global_bar(py):
            idx = self._nearest_index_to_coord(self._x_to_global_coord(px))
        else:
            idx = self._nearest_index_at_x(px)
        if idx != self._hover_index:
            self._hover_index = idx
            if 0 <= idx < len(self._entries):
                entry = self._entries[idx]
                self.datePreviewed.emit(entry.selector, entry.display_date, entry.source)
            self.update()

    def mouseReleaseEvent(self, event: Any) -> None:  # noqa: N802
        if event.button() != MouseButton.LeftButton or not self._dragging:
            return
        self._dragging = False
        self._dragging_global_bar = False
        self._pause_timer.stop()
        self._edge_pan_timer.stop()

        idx = self._nearest_index_to_coord(self._dial_pos)
        if 0 <= idx < len(self._entries):
            self._selected_index = idx
            self._animate_to_pos(self._coords[idx])
            if idx != self._drag_committed_index:
                entry = self._entries[idx]
                self._drag_committed_index = idx
                self.dateCommitted.emit(entry.selector, entry.display_date, entry.source)
        self.update()
        event.accept()

    def wheelEvent(self, event: Any) -> None:  # noqa: N802
        if not self._entries:
            super().wheelEvent(event)
            return
        delta = event.angleDelta().y()
        if delta == 0:
            delta = event.angleDelta().x()
        if delta == 0:
            return

        # Ctrl + Wheel dynamically zooms timeline display density
        if event.modifiers() & KeyboardModifier.ControlModifier:
            next_mode = step_dial_window_mode(self._window_mode, zoom_in=(delta > 0))
            self.set_window_mode(next_mode)
            event.accept()
            return

        step = 1 if delta > 0 else -1
        cur = self._selected_index if self._selected_index >= 0 else len(self._entries) - 1
        target = max(0, min(len(self._entries) - 1, cur + step))
        if target != self._selected_index:
            self._selected_index = target
            self._hover_index = target
            self._animate_to_pos(self._coords[target])
            entry = self._entries[target]
            self.dateCommitted.emit(entry.selector, entry.display_date, entry.source)
        event.accept()

    def leaveEvent(self, event: Any) -> None:  # noqa: N802
        if not self._dragging:
            if self._hover_index != -1:
                self._hover_index = -1
                self.hoverCleared.emit()
            self.setCursor(CursorShape.Arrow)
            self.update()
        super().leaveEvent(event)

    def keyPressEvent(self, event: Any) -> None:  # noqa: N802
        if not self._entries:
            super().keyPressEvent(event)
            return
        k = event.key()
        cur = self._selected_index if self._selected_index >= 0 else len(self._entries) - 1
        target: int | None = None
        if k == Key.Left:
            target = max(0, cur - 1)
        elif k == Key.Right:
            target = min(len(self._entries) - 1, cur + 1)
        elif k == Key.Home:
            target = 0
        elif k == Key.End:
            target = len(self._entries) - 1
        if target is not None:
            self._selected_index = target
            self._animate_to_pos(self._coords[target])
            entry = self._entries[target]
            self.dateCommitted.emit(entry.selector, entry.display_date, entry.source)
            event.accept()
            return
        super().keyPressEvent(event)

    def _on_drag_pause_commit(self) -> None:
        if not self._dragging:
            return
        if 0 <= self._selected_index < len(self._entries):
            if self._selected_index != self._drag_committed_index:
                entry = self._entries[self._selected_index]
                self._drag_committed_index = self._selected_index
                self.dateCommitted.emit(entry.selector, entry.display_date, entry.source)

    # ------------------------------------------------------------------
    # Pure QPainter + QPalette rendering with inline hover/drag pill
    # ------------------------------------------------------------------
    def paintEvent(self, _event: Any) -> None:  # noqa: N802
        painter = QPainter(self)
        painter.setRenderHint(RenderHint.Antialiasing, True)
        pal = QApplication.palette()
        colors = derive_hud_colors(pal)
        w = self.width()
        h = self.height()

        # Recessed 1px dial viewport frame derived purely from QPalette
        recess_bg = QColor(pal.base().color())
        recess_bg.setAlpha(185)
        frame_rect = QRectF(0.5, 0.5, max(1.0, w - 1.0), max(1.0, h - 1.0))
        painter.setPen(QPen(colors["border"], 1.0))
        painter.setBrush(recess_bg)
        painter.drawRoundedRect(frame_rect, 3.0, 3.0)

        if self._loading and not self._entries:
            painter.setPen(colors["muted_text"])
            painter.drawText(QRect(0, 0, w, h), Align.Center, tr("Loading dates..."))
            return

        if not self._entries:
            painter.setPen(colors["muted_text"])
            if self._notice_text:
                msg = self._notice_text
            elif self._raw_entries and (
                self._min_coverage > 0 or self._year_min > 0 or self._year_max > 0
            ):
                msg = tr("No dates match current filter")
            else:
                msg = self._empty_text or tr("No dates in current viewport")
            painter.drawText(QRect(6, 0, max(1, w - 12), h), Align.Center, msg)
            return

        painter.save()
        painter.setClipRect(QRectF(1.0, 1.0, max(1.0, w - 2.0), max(1.0, h - 2.0)))

        win_start, win_end, cursor_frac = self._current_window()
        left_x, right_x = self._inner_bounds()

        year_font = monospace_font(QApplication.font(), -2)
        painter.setFont(year_font)
        fm = QFontMetrics(year_font)

        # Layout vertical zones cleanly across any DPI
        bar_y = float(h - 3)
        label_baseline = int(bar_y - 3)
        tick_bot_major = max(14, label_baseline - fm.ascent() - 2)
        tick_top_major = max(5, tick_bot_major - 10)
        tick_top_minor = tick_top_major + 3
        tick_bot_minor = tick_bot_major - 1

        # Baseline ruler hairline
        painter.setPen(QPen(colors["track"], 1.0))
        painter.drawLine(int(left_x - 8), tick_bot_major, int(right_x + 8), tick_bot_major)

        # Active progress highlight from left edge to cursor
        cursor_x = left_x + cursor_frac * max(1.0, right_x - left_x)
        hl = colors["highlight"]
        hl_track = QColor(hl)
        hl_track.setAlpha(140)
        painter.setPen(QPen(hl_track, 1.5))
        painter.drawLine(int(left_x - 4), tick_bot_major, int(round(cursor_x)), tick_bot_major)

        # Draw ticks and collect year boundaries
        year_label_anchors: list[tuple[float, str]] = []
        prev_year: str | None = None

        for i, (entry, coord) in enumerate(zip(self._entries, self._coords)):
            x = self._coord_to_x(coord, win_start, win_end)
            yr = entry.date[:4] if len(entry.date) >= 4 and entry.date[:4].isdigit() else ""
            is_year_boundary = bool(yr) and yr != prev_year
            if yr:
                prev_year = yr

            if x < -12.0 or x > float(w) + 12.0:
                continue

            xi = int(round(x))
            is_wb_dual = self._dual_source_mode and entry.source == "wayback"
            if is_year_boundary:
                year_label_anchors.append((x, yr))
                tick_col = colors["status_ok"] if is_wb_dual else colors["tick_major"]
                pen = QPen(tick_col, 1.5)
                y0, y1 = tick_top_major - 1, tick_bot_major + 1
            elif entry.is_major:
                tick_col = colors["status_ok"] if is_wb_dual else colors["tick_major"]
                pen = QPen(tick_col, 1.4)
                y0, y1 = tick_top_major, tick_bot_major
            else:
                tick_col = colors["status_ok"] if is_wb_dual else colors["tick_minor"]
                pen = QPen(tick_col, 1.0)
                y0, y1 = tick_top_minor, tick_bot_minor

            if i == self._hover_index:
                pen = QPen(hl, 2.0)
                y0, y1 = tick_top_major - 1, tick_bot_major + 1

            painter.setPen(pen)
            painter.drawLine(xi, y0, xi, y1)
            if is_wb_dual and i != self._hover_index:
                painter.setPen(PenStyle.NoPen)
                painter.setBrush(colors["status_ok"])
                painter.drawEllipse(QPointF(float(xi), float(y0)), 1.4, 1.4)

        if not year_label_anchors and self._entries:
            mid_idx = self._nearest_index_to_coord(0.5 * (win_start + win_end))
            if 0 <= mid_idx < len(self._entries):
                yr = self._entries[mid_idx].date[:4]
                if len(yr) == 4 and yr.isdigit():
                    mx = self._coord_to_x(self._coords[mid_idx], win_start, win_end)
                    year_label_anchors.append((mx, yr))

        # Non-overlapping year labels
        painter.setPen(colors["muted_text"])
        last_right = -1000
        for ax, yr in year_label_anchors:
            tw = fm.horizontalAdvance(yr)
            tx = int(round(ax - tw * 0.5))
            tx = max(6, min(w - tw - 6, tx))
            if tx - last_right < 10:
                continue
            painter.drawText(tx, label_baseline, yr)
            last_right = tx + tw

        # Left & right subtle edge fade vignettes only when off-screen dates exist on that side
        total_min = self._coords[0]
        total_max = self._coords[-1]
        vig_w = min(float(_VIGNETTE_WIDTH_PX), max(6.0, w * 0.12))
        fade_solid = QColor(recess_bg)
        fade_solid.setAlpha(225)
        fade_clear = QColor(recess_bg)
        fade_clear.setAlpha(0)

        if win_start > total_min + 1e-4:
            left_grad = QLinearGradient(0.0, 0.0, vig_w, 0.0)
            left_grad.setColorAt(0.0, fade_solid)
            left_grad.setColorAt(1.0, fade_clear)
            painter.fillRect(QRectF(1.0, 1.0, vig_w, bar_y - 2.0), left_grad)

        if win_end < total_max - 1e-4:
            right_grad = QLinearGradient(float(w) - vig_w, 0.0, float(w), 0.0)
            right_grad.setColorAt(0.0, fade_clear)
            right_grad.setColorAt(1.0, fade_solid)
            painter.fillRect(QRectF(float(w) - vig_w - 1.0, 1.0, vig_w, bar_y - 2.0), right_grad)

        # Top inverted-triangle cursor pointer + vertical highlight hairline
        painter.setPen(QPen(hl, 1.6))
        painter.drawLine(QPointF(cursor_x, 5.0), QPointF(cursor_x, bar_y - 1.0))

        tri = QPolygonF(
            [
                QPointF(cursor_x - 4.5, 1.0),
                QPointF(cursor_x + 4.5, 1.0),
                QPointF(cursor_x, 6.5),
            ]
        )
        painter.setPen(PenStyle.NoPen)
        painter.setBrush(hl)
        painter.drawPolygon(tri)

        # Inline non-flickering hover/drag readout pill inside the track
        active_badge_idx = self._hover_index if self._hover_index >= 0 else (
            self._selected_index if self._dragging else -1
        )
        if 0 <= active_badge_idx < len(self._entries):
            badge_entry = self._entries[active_badge_idx]
            badge_text = self._format_inline_badge(badge_entry)
            badge_w = fm.horizontalAdvance(badge_text) + 10
            badge_h = fm.height() + 2
            anchor_x = self._coord_to_x(self._coords[active_badge_idx], win_start, win_end)
            # Offset pill cleanly to the right (or left near right edge) of the vertical cursor
            bx = anchor_x + 8.0
            if bx + badge_w > float(w - 5):
                bx = anchor_x - badge_w - 8.0
            bx = max(4.0, min(float(w - badge_w - 4), bx))
            by = 2.0
            pill_rect = QRectF(bx, by, float(badge_w), float(badge_h))
            pill_bg = QColor(colors["surface"])
            pill_bg.setAlpha(238)
            painter.setPen(QPen(colors["border"], 1.0))
            painter.setBrush(pill_bg)
            painter.drawRoundedRect(pill_rect, 2.5, 2.5)
            painter.setPen(colors["text"])
            painter.drawText(pill_rect, Align.Center, badge_text)

        # Bottom 2px clickable global time-position bar
        bar_w = max(1.0, float(w - 4))
        painter.fillRect(QRectF(2.0, bar_y, bar_w, 2.0), colors["track"])
        total_span = total_max - total_min
        if total_span > 0.0:
            seg_x0 = 2.0 + ((win_start - total_min) / total_span) * bar_w
            seg_x1 = 2.0 + ((win_end - total_min) / total_span) * bar_w
            seg_w = max(8.0, seg_x1 - seg_x0)
            seg_x0 = min(2.0 + bar_w - seg_w, max(2.0, seg_x0))
        else:
            seg_x0, seg_w = 2.0, bar_w
        seg_color = QColor(hl)
        seg_color.setAlpha(195)
        painter.fillRect(QRectF(seg_x0, bar_y, seg_w, 2.0), seg_color)

        painter.restore()


# Backwards-compatible alias for earlier imports
DateTickSlider = PrecisionDateDial


class _SettingsButton(QToolButton):
    """Icon-only settings button that paints a subtle 6px amber dot ONLY when throttled."""

    def __init__(self, parent: QWidget | None = None) -> None:
        super().__init__(parent)
        self._warn_active = False

    def set_warning_active(self, active: bool) -> None:
        if self._warn_active != active:
            self._warn_active = active
            self.update()

    def paintEvent(self, event: Any) -> None:  # noqa: N802
        super().paintEvent(event)
        if not self._warn_active:
            return
        colors = derive_hud_colors(self.palette())
        p = QPainter(self)
        p.setRenderHint(RenderHint.Antialiasing, True)
        p.setPen(PenStyle.NoPen)
        p.setBrush(colors["status_warn"])
        p.drawEllipse(self.width() - 8, 3, 6, 6)


class TimelineHud(QFrame):
    """Layer 0 wide floating/dockable historical imagery timeline bar (no QGraphicsOpacityEffect)."""

    identifyToggled = pyqtSignal(bool)
    swipeToggled = pyqtSignal(bool)
    swipeOrientationRequested = pyqtSignal()
    swipeBlinkRequested = pyqtSignal()
    swipeSetCompareBRequested = pyqtSignal()
    qaGridToggled = pyqtSignal(bool)
    exportRequested = pyqtSignal()
    settingsRequested = pyqtSignal()
    snapshotRequested = pyqtSignal()
    binaryPathRequested = pyqtSignal()
    stopAndRemoveRequested = pyqtSignal()
    languageModeSelected = pyqtSignal(str)
    dockModeToggled = pyqtSignal(bool)
    closeRequested = pyqtSignal()

    def __init__(
        self,
        state: PluginState,
        canvas: Any,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._state = state
        self._canvas = canvas
        self._viewport = canvas.viewport() if canvas is not None else None
        self._docked: bool = bool(QSettings().value("gehi/hud_docked", False, type=bool))
        self._hovered: bool = False
        self._drag_origin: QPoint | None = None
        self._resizing_edge: bool = False
        self._resize_start_global_x: int = 0
        self._resize_start_width: int = 0
        self._pending_step_delta: int = 0
        self._syncing_source_combo: bool = False
        self._applying_theme: bool = False
        self._qa_grid_active: bool = False

        # Render-gated timelapse playback state
        self._playing: bool = False
        self._waiting_for_render: bool = False
        try:
            saved_interval = int(QSettings().value("gehi/timelapse_interval_ms", 1500))
        except (TypeError, ValueError):
            saved_interval = 1500
        self._timelapse_interval_ms: int = max(400, min(10_000, saved_interval))

        self.setObjectName("GehiTimelineHud")
        self.setMouseTracking(True)
        self.setAttribute(WidgetAttribute.StyledBackground, True)
        self.setFrameShape(FrameShape.StyledPanel)

        # Coalesced prev/next step debounce (120ms)
        self._step_timer = QTimer(self)
        self._step_timer.setSingleShot(True)
        self._step_timer.setInterval(_STEP_COALESCE_MS)
        self._step_timer.timeout.connect(self._flush_step_delta)

        # Render-gated timelapse pacing timer
        self._play_timer = QTimer(self)
        self._play_timer.setSingleShot(True)
        self._play_timer.timeout.connect(self._on_timelapse_tick)

        self._play_watchdog = QTimer(self)
        self._play_watchdog.setSingleShot(True)
        self._play_watchdog.setInterval(4000)
        self._play_watchdog.timeout.connect(self._on_timelapse_watchdog)

        # Post-show relayout timer ensures first-show Qt style polish never leaves controls cramped
        self._post_show_timer = QTimer(self)
        self._post_show_timer.setSingleShot(True)
        self._post_show_timer.setInterval(0)
        self._post_show_timer.timeout.connect(self._on_post_show_relayout)

        self._build_ui()
        self._connect_state()
        self._sync_control_metrics()
        self._apply_geometry_constraints()
        self._apply_theme()

        if self._viewport is not None:
            self._viewport.installEventFilter(self)
            if not self._docked:
                self.position_floating()

    def _build_ui(self) -> None:
        layout = QHBoxLayout(self)
        layout.setContentsMargins(8, 5, 8, 5)
        layout.setSpacing(5)

        # 1. Source selector (fixed-width data-state label prevents first-load layout overflow)
        self._source_combo = QComboBox(self)
        self._source_combo.setFocusPolicy(FocusPolicy.ClickFocus)
        self._source_combo.setSizeAdjustPolicy(ComboSizeAdjustPolicy.AdjustToContents)
        self._source_combo.setSizePolicy(make_size_policy(SizePolicy.Fixed, SizePolicy.Fixed))
        self._populate_source_combo()
        self._source_combo.currentIndexChanged.connect(self._on_source_combo_changed)
        layout.addWidget(self._source_combo, 0, Align.VCenter)

        # 2. Previous date (icon-only)
        self._prev_btn = self._make_icon_btn(
            bundled="gehi_prev.svg",
            themes=("mActionArrowLeft.svg",),
            tooltip=tr("Previous available date (Left)"),
        )
        self._prev_btn.clicked.connect(lambda: self._queue_step(-1))
        layout.addWidget(self._prev_btn, 0, Align.VCenter)

        # 3. Plan A forward desktop timeline track with edge-follow window
        self._slider = PrecisionDateDial(self)
        self._slider.datePreviewed.connect(self._on_slider_previewed)
        self._slider.hoverCleared.connect(self._on_slider_hover_cleared)
        self._slider.dateCommitted.connect(self._on_slider_committed)
        self._slider.filterSettingsChanged.connect(self._rebuild_date_menu)
        layout.addWidget(self._slider, 1, Align.VCenter)

        # 4. Next date (icon-only)
        self._next_btn = self._make_icon_btn(
            bundled="gehi_next.svg",
            themes=("mActionArrowRight.svg",),
            tooltip=tr("Next available date (Right)"),
        )
        self._next_btn.clicked.connect(lambda: self._queue_step(1))
        layout.addWidget(self._next_btn, 0, Align.VCenter)

        # 4b. Timelapse Play/Pause toggle (icon-only)
        self._play_btn = self._make_icon_btn(
            bundled="gehi_play.svg",
            themes=("mActionPlay.svg",),
            tooltip=tr("Play timelapse"),
            checkable=True,
        )
        self._play_btn.toggled.connect(self._on_play_toggled)
        layout.addWidget(self._play_btn, 0, Align.VCenter)

        # 5. Current date pill (fixed monospace width prevents HUD jitter during scrub/hover)
        self._date_btn = QToolButton(self)
        self._date_btn.setAutoRaise(True)
        self._date_btn.setToolButtonStyle(ToolButtonStyle.TextOnly)
        self._date_btn.setPopupMode(ToolButtonPopupMode.InstantPopup)
        self._date_btn.setFont(monospace_font(QApplication.font(), 0))
        self._date_btn.setToolTip(tr("Select imagery date"))
        self._date_menu = QMenu(self._date_btn)
        self._date_btn.setMenu(self._date_menu)
        layout.addWidget(self._date_btn, 0, Align.VCenter)

        # Thin separator
        layout.addWidget(self._make_vsep(), 0, Align.VCenter)

        # 6. Zoom lock pill (fixed width for Z20* + icon prevents jitter)
        self._lock_btn = QToolButton(self)
        self._lock_btn.setAutoRaise(True)
        self._lock_btn.setCheckable(True)
        self._lock_btn.setToolButtonStyle(ToolButtonStyle.TextBesideIcon)
        self._lock_btn.setIcon(load_icon("gehi_zoom_lock.svg"))
        self._lock_btn.setIconSize(QSize(16, 16))
        self._lock_btn.setFont(monospace_font(QApplication.font(), -1))
        self._lock_btn.setContextMenuPolicy(ContextMenuPolicy.CustomContextMenu)
        self._lock_btn.clicked.connect(self._on_lock_clicked)
        self._lock_btn.customContextMenuRequested.connect(self._show_lock_context_menu)
        layout.addWidget(self._lock_btn, 0, Align.VCenter)

        # 7. Tile Identify toggle (icon-only)
        self._identify_btn = self._make_icon_btn(
            bundled="gehi_identify.svg",
            themes=("mActionIdentify.svg",),
            tooltip=tr("Tile Identify tool"),
            checkable=True,
        )
        self._identify_btn.toggled.connect(self.identifyToggled.emit)
        layout.addWidget(self._identify_btn, 0, Align.VCenter)

        # 7b. A/B Swipe comparison toggle (icon-only)
        self._swipe_btn = self._make_icon_btn(
            bundled="gehi_swipe.svg",
            themes=("mActionSplitParts.svg",),
            tooltip=tr("Toggle A/B swipe comparison"),
            checkable=True,
        )
        self._swipe_btn.toggled.connect(self.swipeToggled.emit)
        layout.addWidget(self._swipe_btn, 0, Align.VCenter)

        # 8. Pin / Float toggle (icon-only)
        self._pin_btn = self._make_icon_btn(
            bundled="gehi_pin.svg",
            themes=("mActionPin.svg",),
            tooltip=tr("Pin timeline to top toolbar"),
            checkable=True,
        )
        self._pin_btn.setChecked(self._docked)
        self._pin_btn.clicked.connect(self._on_pin_clicked)
        layout.addWidget(self._pin_btn, 0, Align.VCenter)

        # 9. Settings menu button (icon-only + silent amber throttle dot)
        self._menu_btn = _SettingsButton(self)
        self._menu_btn.setAutoRaise(True)
        self._menu_btn.setToolButtonStyle(ToolButtonStyle.IconOnly)
        self._menu_btn.setPopupMode(ToolButtonPopupMode.InstantPopup)
        self._menu_btn.setIcon(load_icon("gehi_menu.svg", ("mActionOptions.svg",)))
        self._menu_btn.setIconSize(QSize(16, 16))
        self._menu_btn.setToolTip(tr("More options"))
        self._settings_menu = QMenu(self._menu_btn)
        self._settings_menu.aboutToShow.connect(self._rebuild_settings_menu)
        self._menu_btn.setMenu(self._settings_menu)
        layout.addWidget(self._menu_btn, 0, Align.VCenter)

        # 10. Close HUD button (icon-only; hides HUD without removing layer or stopping server)
        self._close_btn = self._make_icon_btn(
            bundled="gehi_close.svg",
            themes=("mIconClose.svg",),
            tooltip=tr("Hide timeline HUD (keep layer and service running)"),
        )
        self._close_btn.clicked.connect(self.closeRequested.emit)
        layout.addWidget(self._close_btn, 0, Align.VCenter)

        self._refresh_date_pill()
        self._refresh_lock_pill()
        self._refresh_pin_tooltip()

    def _make_icon_btn(
        self,
        *,
        bundled: str,
        themes: tuple[str, ...],
        tooltip: str,
        checkable: bool = False,
    ) -> QToolButton:
        btn = QToolButton(self)
        btn.setAutoRaise(True)
        btn.setCheckable(checkable)
        btn.setToolButtonStyle(ToolButtonStyle.IconOnly)
        btn.setIcon(load_icon(bundled, themes))
        btn.setIconSize(QSize(16, 16))
        btn.setToolTip(tooltip)
        return btn

    def _make_vsep(self) -> QFrame:
        sep = QFrame(self)
        sep.setFrameShape(FrameShape.VLine)
        sep.setFixedHeight(20)
        return sep

    def _sync_control_metrics(self, max_hud_width: int | None = None) -> None:
        """Computes font/DPI-aware heights and fixed anti-jitter control widths.

        When `max_hud_width` is given and narrower than the natural sum of controls
        (e.g. narrow canvas with multiple QGIS docks open or high-DPI scaling),
        proportionally trims flexible pill/combo/dial minimums so QHBoxLayout never
        overflows or overlaps sibling widgets.
        """
        app_font = QApplication.font()
        base_fm = QFontMetrics(app_font)
        fm_h = base_fm.height()

        self._slider.sync_font_metrics()
        btn_sz = max(26, fm_h + 10)
        icon_btns = (
            self._prev_btn,
            self._next_btn,
            self._play_btn,
            self._identify_btn,
            self._swipe_btn,
            self._pin_btn,
            self._menu_btn,
            self._close_btn,
        )
        for btn in icon_btns:
            btn.setFixedSize(btn_sz, btn_sz)

        # Natural anti-jitter widths for data-state controls
        date_font = monospace_font(app_font, 0)
        self._date_btn.setFont(date_font)
        date_fm = QFontMetrics(date_font)
        date_w = max(
            date_fm.horizontalAdvance("2024-12-31 G"),
            date_fm.horizontalAdvance(tr("Latest")),
        ) + 22

        lock_font = monospace_font(app_font, -1)
        self._lock_btn.setFont(lock_font)
        lock_fm = QFontMetrics(lock_font)
        lock_w = (
            max(
                lock_fm.horizontalAdvance("Z20*"),
                lock_fm.horizontalAdvance(tr("Auto")),
            )
            + 16
            + 26
        )

        combo_fm = QFontMetrics(self._source_combo.font())
        source_labels = (
            tr("Google Historical"),
            tr("Esri Wayback"),
            tr("Google + Esri"),
            tr("Google Latest"),
        )
        combo_w = max(combo_fm.horizontalAdvance(lbl) for lbl in source_labels) + 34

        dial_min_w = 120

        # Mathematical no-overlap budget guard when constrained by viewport width
        if max_hud_width is not None and max_hud_width > 0:
            # 13 widgets => 12 gaps of 5px + 16px horizontal margins + 3px separator + 4px frame
            chrome_w = 16 + 12 * 5 + 3 + 4 + len(icon_btns) * btn_sz
            avail = max(240, int(max_hud_width) - chrome_w)
            needed = combo_w + date_w + lock_w + dial_min_w
            if needed > avail:
                excess = needed - avail
                # First allow dial minimum to compress down to 80px
                trim_dial = min(excess, dial_min_w - 80)
                dial_min_w -= trim_dial
                excess -= trim_dial
                # Then proportionally trim combo/date/lock pills down to readable floors
                if excess > 0:
                    floors = (84, 78, 56)
                    cur = [combo_w, date_w, lock_w]
                    slack = [max(0, c - f) for c, f in zip(cur, floors)]
                    total_slack = sum(slack)
                    if total_slack > 0:
                        for i in range(3):
                            cut = min(slack[i], int(round(excess * slack[i] / total_slack)))
                            cur[i] -= cut
                        # Handle rounding remainder
                        rem = (sum(cur) + dial_min_w) - avail
                        for i in range(3):
                            if rem <= 0:
                                break
                            extra = min(rem, max(0, cur[i] - floors[i]))
                            cur[i] -= extra
                            rem -= extra
                        combo_w, date_w, lock_w = cur

        self._slider.setMinimumWidth(dial_min_w)
        self._date_btn.setFixedWidth(date_w)
        self._date_btn.setMinimumHeight(btn_sz)
        self._lock_btn.setFixedWidth(lock_w)
        self._lock_btn.setMinimumHeight(btn_sz)
        self._source_combo.setFixedWidth(combo_w)
        self._source_combo.setFixedHeight(btn_sz)

        # Flexible DPI-safe minimum height instead of hardcoded 44px
        self.setMinimumHeight(self._slider.height() + 10)
        self.setMaximumHeight(16777215)

    def _apply_geometry_constraints(self) -> None:
        """Isolates docked QToolBar layout policy from floating canvas overlay geometry."""
        if self._docked:
            self.setSizePolicy(make_size_policy(SizePolicy.Expanding, SizePolicy.Preferred))
            self.setMinimumWidth(680)
            self.setMaximumWidth(16777215)
        else:
            self.setSizePolicy(make_size_policy(SizePolicy.Preferred, SizePolicy.Preferred))
            self.setMinimumWidth(640)
            self.setMaximumWidth(16777215)
        self.updateGeometry()

    def _populate_source_combo(self) -> None:
        self._syncing_source_combo = True
        cur = self._state.source
        self._source_combo.clear()
        items = (
            ("google", tr("Google Historical")),
            ("wayback", tr("Esri Wayback")),
            ("all", tr("Google + Esri")),
            ("google_default", tr("Google Latest")),
        )
        sel_idx = 0
        for idx, (val, label) in enumerate(items):
            self._source_combo.addItem(label, val)
            if val == cur:
                sel_idx = idx
        self._source_combo.setCurrentIndex(sel_idx)
        self._syncing_source_combo = False

    def _connect_state(self) -> None:
        self._state.sourceChanged.connect(self._on_state_source_changed)
        self._state.dateChanged.connect(self._on_state_date_changed)
        self._state.datesUpdated.connect(self._on_state_dates_updated)
        self._state.datesLoadingChanged.connect(self._slider.set_loading)
        self._state.datesNoticeChanged.connect(self._slider.set_notice_text)
        self._state.zoomLockChanged.connect(self._on_state_zoom_lock_changed)
        self._state.throttleWarningChanged.connect(self._on_throttle_changed)

    def cleanup(self) -> None:
        self.set_playing(False)
        self._step_timer.stop()
        self._post_show_timer.stop()
        if self._viewport is not None:
            try:
                self._viewport.removeEventFilter(self)
            except Exception:
                pass

    def sync_layout_now(self) -> None:
        """Forces Qt style polish, refreshes font metrics, and activates the HUD layout."""
        self.ensurePolished()
        self._sync_control_metrics()
        lay = self.layout()
        if lay is not None:
            lay.invalidate()
            lay.activate()
        self.updateGeometry()

    def _on_post_show_relayout(self) -> None:
        if not self.isVisible():
            return
        if self._docked:
            self.sync_layout_now()
        else:
            self.position_floating()

    @property
    def is_docked(self) -> bool:
        return self._docked

    @property
    def dial(self) -> PrecisionDateDial:
        return self._slider

    def is_playing(self) -> bool:
        return self._playing

    def playback_interval_ms(self) -> int:
        return self._timelapse_interval_ms

    def set_timelapse_interval_ms(self, interval_ms: int) -> None:
        clamped = max(400, min(10_000, int(interval_ms)))
        self._timelapse_interval_ms = clamped
        QSettings().setValue("gehi/timelapse_interval_ms", clamped)

    def set_playing(self, playing: bool) -> None:
        want = bool(playing)
        if want and self._slider.entry_count() < 2:
            want = False
        self._playing = want
        self._waiting_for_render = False
        self._play_timer.stop()
        self._play_watchdog.stop()
        if self._play_btn.isChecked() != want:
            self._play_btn.blockSignals(True)
            self._play_btn.setChecked(want)
            self._play_btn.blockSignals(False)
        self._refresh_play_button()
        if want:
            self._play_timer.start(self._timelapse_interval_ms)

    def notify_frame_rendered(self) -> None:
        """Called on map canvas renderComplete to pace timelapse without piling up frames."""
        if not self._playing or not self._waiting_for_render:
            return
        self._waiting_for_render = False
        self._play_watchdog.stop()
        self._play_timer.start(self._timelapse_interval_ms)

    def _on_play_toggled(self, checked: bool) -> None:
        self.set_playing(checked)

    def _on_timelapse_tick(self) -> None:
        if not self._playing:
            return
        count = self._slider.entry_count()
        if count < 2:
            self.set_playing(False)
            return
        cur_idx = self._slider.selected_index()
        next_idx = 0 if (cur_idx < 0 or cur_idx + 1 >= count) else cur_idx + 1
        entry = self._slider.entry_at(next_idx)
        if entry is None:
            self.set_playing(False)
            return
        self._waiting_for_render = True
        self._play_watchdog.start()
        self._state.set_date(entry.selector, entry.display_date, item_source=entry.source)

    def _on_timelapse_watchdog(self) -> None:
        if not self._playing or not self._waiting_for_render:
            return
        self._waiting_for_render = False
        self._play_timer.start(self._timelapse_interval_ms)

    def _refresh_play_button(self) -> None:
        if self._playing:
            self._play_btn.setIcon(load_icon("gehi_pause.svg", ("mActionPause.svg",)))
            self._play_btn.setToolTip(tr("Pause timelapse"))
        else:
            self._play_btn.setIcon(load_icon("gehi_play.svg", ("mActionPlay.svg",)))
            self._play_btn.setToolTip(tr("Play timelapse"))

    def set_swipe_checked(self, checked: bool) -> None:
        if self._swipe_btn.isChecked() != checked:
            self._swipe_btn.blockSignals(True)
            self._swipe_btn.setChecked(checked)
            self._swipe_btn.blockSignals(False)

    def set_qa_grid_active(self, active: bool) -> None:
        self._qa_grid_active = bool(active)

    def set_docked_visual(self, docked: bool) -> None:
        self._docked = docked
        QSettings().setValue("gehi/hud_docked", docked)
        self._pin_btn.setChecked(docked)
        self._refresh_pin_tooltip()
        self._apply_geometry_constraints()
        self._apply_theme()

    def set_identify_checked(self, checked: bool) -> None:
        if self._identify_btn.isChecked() != checked:
            self._identify_btn.blockSignals(True)
            self._identify_btn.setChecked(checked)
            self._identify_btn.blockSignals(False)

    def position_floating(self) -> None:
        """Restores saved floating width & position, defaulting to wide ~62% viewport at top-left."""
        if self._docked or self._viewport is None:
            return
        self.ensurePolished()
        vp_w = self._viewport.width()
        max_avail_w = max(480, vp_w - 2 * _HUD_MARGIN)
        self._sync_control_metrics(max_hud_width=max_avail_w)
        lay = self.layout()
        if lay is not None:
            lay.invalidate()

        min_hint = self.minimumSizeHint()
        lay_min = lay.minimumSize() if lay is not None else min_hint
        min_needed_w = max(min_hint.width(), lay_min.width())
        min_needed_h = max(self.minimumHeight(), min_hint.height(), lay_min.height())

        settings = QSettings()
        saved_w_raw = settings.value("gehi/hud_width", None)
        saved_w = int(saved_w_raw) if saved_w_raw is not None else None

        target_w = compute_floating_hud_width(
            vp_w, saved_width=saved_w, min_hint_width=min_needed_w
        )
        # Ensure floating minimumWidth never forces layout narrower than actual non-overlapping need
        self.setMinimumWidth(min(target_w, min_needed_w))
        self.resize(target_w, min_needed_h)
        if lay is not None:
            lay.activate()

        saved_x = settings.value("gehi/hud_pos_x", None)
        saved_y = settings.value("gehi/hud_pos_y", None)
        if saved_x is not None and saved_y is not None:
            x, y = int(saved_x), int(saved_y)
        else:
            x, y = _HUD_MARGIN, _HUD_MARGIN

        clamped = self._clamp_to_viewport(QPoint(x, y))
        self.move(clamped)
        self.raise_()

    def _clamp_to_viewport(self, pos: QPoint) -> QPoint:
        if self._viewport is None:
            return pos
        max_x = max(_HUD_MARGIN, self._viewport.width() - self.width() - _HUD_MARGIN)
        max_y = max(_HUD_MARGIN, self._viewport.height() - self.height() - _HUD_MARGIN)
        return QPoint(
            max(_HUD_MARGIN, min(max_x, pos.x())),
            max(_HUD_MARGIN, min(max_y, pos.y())),
        )

    def retranslate_ui(self) -> None:
        self._populate_source_combo()
        self._prev_btn.setToolTip(tr("Previous available date (Left)"))
        self._next_btn.setToolTip(tr("Next available date (Right)"))
        self._date_btn.setToolTip(tr("Select imagery date"))
        self._identify_btn.setToolTip(tr("Tile Identify tool"))
        self._swipe_btn.setToolTip(tr("Toggle A/B swipe comparison"))
        self._refresh_play_button()
        self._menu_btn.setToolTip(tr("More options"))
        self._close_btn.setToolTip(tr("Hide timeline HUD (keep layer and service running)"))
        self._refresh_pin_tooltip()
        self._refresh_date_pill()
        self._refresh_lock_pill()
        self._sync_control_metrics()
        self._slider.set_empty_text(
            tr("Google Latest")
            if self._state.source == "google_default"
            else tr("No dates in current viewport")
        )
        self._rebuild_date_menu()
        if not self._docked:
            self.position_floating()

    def _refresh_pin_tooltip(self) -> None:
        self._pin_btn.setToolTip(
            tr("Float timeline over map canvas")
            if self._docked
            else tr("Pin timeline to top toolbar")
        )

    def _refresh_date_pill(
        self, override_text: str | None = None, override_source: str = ""
    ) -> None:
        is_dual = self._state.source == "all"
        if override_text is not None:
            if is_dual and override_source in ("google", "wayback"):
                suffix = " E" if override_source == "wayback" else " G"
                self._date_btn.setText(f"{override_text}{suffix}")
            else:
                self._date_btn.setText(override_text)
            return
        if self._state.source == "google_default" or self._state.date == "latest":
            self._date_btn.setText(tr("Latest"))
        else:
            base = self._state.display_date or self._state.date
            if is_dual:
                suffix = " E" if self._state.effective_render_source == "wayback" else " G"
                self._date_btn.setText(f"{base}{suffix}")
            else:
                self._date_btn.setText(base)

    def _refresh_lock_pill(self) -> None:
        locked = self._state.locked_zoom
        suspended = self._state.lock_suspended
        cur_z = self._state.canvas_zoom
        lat = self._state.canvas_center_lat
        cur_gsd = format_gsd(gsd_meters_at_lat(lat, cur_z))

        self._lock_btn.blockSignals(True)
        self._lock_btn.setChecked(locked is not None)
        self._lock_btn.blockSignals(False)

        if locked is None:
            self._lock_btn.setText(tr("Auto"))
            self._lock_btn.setToolTip(
                tr(
                    "Auto zoom (Z{z}, {gsd}). Click to lock current zoom, right-click for levels.",
                    z=cur_z,
                    gsd=cur_gsd,
                )
            )
        elif suspended:
            lock_gsd = format_gsd(gsd_meters_at_lat(lat, locked))
            self._lock_btn.setText(f"Z{locked}*")
            self._lock_btn.setToolTip(
                tr(
                    "Zoom lock Z{z} ({gsd}) paused: exceeds Z{cur} + {delta} limit (zoom in to resume)",
                    z=locked,
                    gsd=lock_gsd,
                    cur=cur_z,
                    delta=ZOOM_LOCK_MAX_DELTA,
                )
            )
        else:
            lock_gsd = format_gsd(gsd_meters_at_lat(lat, locked))
            self._lock_btn.setText(f"Z{locked}")
            self._lock_btn.setToolTip(
                tr(
                    "Zoom locked to Z{z} ({gsd}). Click to unlock, right-click for levels.",
                    z=locked,
                    gsd=lock_gsd,
                )
            )
        self._apply_lock_style()

    def _make_date_action(self, entry: DateEntry, parent_menu: QMenu) -> QAction:
        is_dual = self._state.source == "all"
        tag = (" [E]" if entry.source == "wayback" else " [G]") if is_dual else ""
        if entry.source == "wayback" and entry.release_num is not None:
            label = f"{entry.display_date}{tag} ({entry.coverage_pct}%, r{entry.release_num})"
        else:
            label = f"{entry.display_date}{tag} ({entry.coverage_pct}%)"
        act = QAction(label, parent_menu)
        act.setCheckable(True)
        src_match = (not is_dual) or (self._state.effective_render_source == entry.source)
        act.setChecked(
            src_match
            and (
                self._state.date == entry.selector
                or self._state.display_date == entry.display_date
            )
        )
        act.triggered.connect(
            lambda _checked=False, sel=entry.selector, disp=entry.display_date, src=entry.source: self._state.set_date(
                sel, disp, item_source=src
            )
        )
        return act

    def _rebuild_date_menu(self) -> None:
        """Builds 5-year grouped descending date menu, highlighting active period and date."""
        self._date_menu.clear()
        latest_act = QAction(tr("Latest"), self._date_menu)
        latest_act.setCheckable(True)
        latest_act.setChecked(self._state.date == "latest")
        latest_act.triggered.connect(lambda: self._state.set_date("latest", ""))
        self._date_menu.addAction(latest_act)

        entries = self._slider.filtered_entries() or self._state.dates
        if not entries:
            return

        self._date_menu.addSeparator()
        active_date_str = self._state.display_date or self._state.date
        active_bucket = ""
        if len(active_date_str) >= 4 and active_date_str[:4].isdigit():
            ay = int(active_date_str[:4])
            a_start = (ay // 5) * 5
            active_bucket = f"{a_start}-{a_start + 4}"

        grouped = group_entries_by_year_span(entries, span_years=5)
        for bucket_label, bucket_entries in grouped:
            if len(bucket_entries) == 1:
                self._date_menu.addAction(self._make_date_action(bucket_entries[0], self._date_menu))
                continue

            title = tr("{year} ({count})", year=bucket_label, count=len(bucket_entries))
            sub = self._date_menu.addMenu(title)
            if bucket_label == active_bucket and self._state.date != "latest":
                act_font = sub.menuAction().font()
                act_font.setBold(True)
                sub.menuAction().setFont(act_font)

            add_year_dividers = len(bucket_entries) > 6
            prev_yr = ""
            for entry in bucket_entries:
                yr = entry.date[:4]
                if add_year_dividers and prev_yr and yr != prev_yr:
                    sub.addSeparator()
                prev_yr = yr
                sub.addAction(self._make_date_action(entry, sub))

    def _rebuild_settings_menu(self) -> None:
        menu = self._settings_menu
        menu.clear()

        export_act = QAction(
            load_icon("gehi_export.svg", ("mActionFileSaveAs.svg",)),
            tr("Quick export imagery..."),
            menu,
        )
        export_act.triggered.connect(self.exportRequested.emit)
        menu.addAction(export_act)

        qa_act = QAction(
            load_icon("gehi_qa.svg", ("mActionShowAllLayers.svg",)),
            tr("Toggle Tile QA Grid overlay"),
            menu,
        )
        qa_act.setCheckable(True)
        qa_act.setChecked(self._qa_grid_active)
        qa_act.triggered.connect(self.qaGridToggled.emit)
        menu.addAction(qa_act)

        snap_act = QAction(
            load_icon("gehi_snapshot.svg", ("mActionAddRasterLayer.svg",)),
            tr("Pin current date as snapshot layer"),
            menu,
        )
        snap_act.triggered.connect(self.snapshotRequested.emit)
        menu.addAction(snap_act)

        swipe_menu = menu.addMenu(tr("A/B swipe comparison"))
        sw_toggle = QAction(tr("Enable A/B swipe"), swipe_menu)
        sw_toggle.setCheckable(True)
        sw_toggle.setChecked(self._swipe_btn.isChecked())
        sw_toggle.triggered.connect(self.swipeToggled.emit)
        swipe_menu.addAction(sw_toggle)

        sw_set_b = QAction(tr("Set current date as Compare B"), swipe_menu)
        sw_set_b.triggered.connect(self.swipeSetCompareBRequested.emit)
        swipe_menu.addAction(sw_set_b)

        sw_orient = QAction(tr("Switch vertical / horizontal split"), swipe_menu)
        sw_orient.setEnabled(self._swipe_btn.isChecked())
        sw_orient.triggered.connect(self.swipeOrientationRequested.emit)
        swipe_menu.addAction(sw_orient)

        sw_blink = QAction(tr("Blink A / B (Space)"), swipe_menu)
        sw_blink.setEnabled(self._swipe_btn.isChecked())
        sw_blink.triggered.connect(self.swipeBlinkRequested.emit)
        swipe_menu.addAction(sw_blink)

        play_menu = menu.addMenu(tr("Timelapse speed"))
        for ms, label in (
            (800, tr("Fast (0.8 s)")),
            (1500, tr("Normal (1.5 s)")),
            (2500, tr("Slow (2.5 s)")),
        ):
            act = QAction(label, play_menu)
            act.setCheckable(True)
            act.setChecked(self._timelapse_interval_ms == ms)
            act.triggered.connect(lambda _c=False, v=ms: self.set_timelapse_interval_ms(v))
            play_menu.addAction(act)

        menu.addSeparator()

        dial_menu = menu.addMenu(tr("Timeline dial"))
        self._slider.populate_settings_menu(dial_menu)

        mode_menu = menu.addMenu(tr("Tile loading mode"))
        for mode_id, mode_label in (
            ("wmts512", tr("WMTS 512px (Recommended)")),
            ("xyz256", tr("XYZ 256px")),
        ):
            act = QAction(mode_label, mode_menu)
            act.setCheckable(True)
            act.setChecked(self._state.render_mode == mode_id)
            act.triggered.connect(
                lambda _checked=False, m=mode_id: self._state.set_render_mode(m)
            )
            mode_menu.addAction(act)

        lang_menu = menu.addMenu(tr("Language"))
        cur_lang = get_language_mode()
        for lang_id, lang_label in (
            ("auto", tr("Follow QGIS")),
            ("zh_CN", tr("Simplified Chinese")),
            ("en", tr("English")),
        ):
            act = QAction(lang_label, lang_menu)
            act.setCheckable(True)
            act.setChecked(cur_lang == lang_id)
            act.triggered.connect(
                lambda _checked=False, lm=lang_id: self.languageModeSelected.emit(lm)
            )
            lang_menu.addAction(act)

        settings_act = QAction(
            load_icon("gehi_menu.svg", ("mActionOptions.svg",)),
            tr("Settings and diagnostics..."),
            menu,
        )
        settings_act.triggered.connect(self.settingsRequested.emit)
        menu.addAction(settings_act)

        bin_act = QAction(tr("Set gehi binary path..."), menu)
        bin_act.triggered.connect(self.binaryPathRequested.emit)
        menu.addAction(bin_act)

        menu.addSeparator()

        info = self._state.server_info
        if info is not None:
            status_text = tr("Service status: Running ({url})", url=info.url)
        elif self._state.server_status == "starting":
            status_text = tr("Service status: Starting...")
        else:
            status_text = tr("Service status: Stopped")
        status_act = QAction(status_text, menu)
        status_act.setEnabled(False)
        menu.addAction(status_act)

        if self._state.throttle_events > 0:
            warn_act = QAction(
                tr(
                    "Upstream rate limiting detected ({count} events); AIMD throttling active",
                    count=self._state.throttle_events,
                ),
                menu,
            )
            warn_act.setEnabled(False)
            menu.addAction(warn_act)

        menu.addSeparator()

        stop_act = QAction(tr("Remove GEHi layer and stop service"), menu)
        stop_act.triggered.connect(self.stopAndRemoveRequested.emit)
        menu.addAction(stop_act)

    def _on_source_combo_changed(self, index: int) -> None:
        if self._syncing_source_combo or index < 0:
            return
        src = str(self._source_combo.itemData(index, ItemDataRole.UserRole) or "google")
        self._state.set_source(src)

    def _on_state_source_changed(self, source: str) -> None:
        self.set_playing(False)
        self._syncing_source_combo = True
        for i in range(self._source_combo.count()):
            if self._source_combo.itemData(i, ItemDataRole.UserRole) == source:
                self._source_combo.setCurrentIndex(i)
                break
        self._syncing_source_combo = False

        is_default_only = source == "google_default"
        self._prev_btn.setEnabled(not is_default_only)
        self._next_btn.setEnabled(not is_default_only)
        self._date_btn.setEnabled(not is_default_only)
        self._slider.set_dual_source_mode(source == "all")
        self._slider.set_empty_text(
            tr("Google Latest") if is_default_only else tr("No dates in current viewport")
        )
        self._refresh_date_pill()
        self._rebuild_date_menu()

    def _on_state_date_changed(self, selector: str, _display: str) -> None:
        self._slider.set_selected_selector(
            selector, animate=True, item_source=self._state.effective_render_source
        )
        self._refresh_date_pill()
        self._rebuild_date_menu()

    def _on_state_dates_updated(self, entries: list[DateEntry]) -> None:
        self._slider.set_dual_source_mode(self._state.source == "all")
        self._slider.set_entries(
            entries,
            self._state.date,
            current_item_source=self._state.effective_render_source,
        )
        self._refresh_date_pill()
        self._rebuild_date_menu()

    def _on_state_zoom_lock_changed(self, _locked: Any, _susp: bool, _cz: int) -> None:
        self._refresh_lock_pill()

    def _on_throttle_changed(self, count: int) -> None:
        self._menu_btn.set_warning_active(count > 0)
        if count > 0:
            self._menu_btn.setToolTip(
                tr(
                    "Upstream rate limiting detected ({count} events); AIMD throttling active",
                    count=count,
                )
            )
        else:
            self._menu_btn.setToolTip(tr("More options"))

    def _on_slider_previewed(self, _selector: str, display: str, item_source: str) -> None:
        self._refresh_date_pill(override_text=display, override_source=item_source)

    def _on_slider_hover_cleared(self) -> None:
        self._refresh_date_pill()

    def _on_slider_committed(self, selector: str, display: str, item_source: str) -> None:
        self.set_playing(False)
        self._state.set_date(selector, display, item_source=item_source)

    def _queue_step(self, delta: int) -> None:
        count = self._slider.entry_count()
        if count == 0:
            return
        cur = self._slider.selected_index()
        if cur < 0:
            cur = count - 1
        self._pending_step_delta += delta
        preview_idx = max(0, min(count - 1, cur + self._pending_step_delta))
        entry = self._slider.entry_at(preview_idx)
        if entry is not None:
            self._slider.set_selected_selector(
                entry.selector, animate=True, item_source=entry.source
            )
            self._refresh_date_pill(override_text=entry.display_date, override_source=entry.source)
        self._step_timer.start()

    def _flush_step_delta(self) -> None:
        self._pending_step_delta = 0
        idx = self._slider.selected_index()
        entry = self._slider.entry_at(idx)
        if entry is not None:
            self._state.set_date(entry.selector, entry.display_date, item_source=entry.source)

    def _on_lock_clicked(self) -> None:
        self._state.toggle_zoom_lock()

    def _show_lock_context_menu(self, pos: QPoint) -> None:
        menu = QMenu(self._lock_btn)
        lat = self._state.canvas_center_lat
        cur_z = self._state.canvas_zoom
        cur_gsd = format_gsd(gsd_meters_at_lat(lat, cur_z))

        auto_act = QAction(tr("Unlock zoom (Auto)"), menu)
        auto_act.setCheckable(True)
        auto_act.setChecked(self._state.locked_zoom is None)
        auto_act.triggered.connect(lambda: self._state.set_locked_zoom(None))
        menu.addAction(auto_act)

        cur_act = QAction(
            tr("Lock to current zoom (Z{z} | {gsd})", z=cur_z, gsd=cur_gsd), menu
        )
        cur_act.triggered.connect(lambda: self._state.set_locked_zoom(cur_z))
        menu.addAction(cur_act)
        menu.addSeparator()

        for z in range(10, 21):
            gsd_str = format_gsd(gsd_meters_at_lat(lat, z))
            act = QAction(tr("Z{z} | {gsd}", z=z, gsd=gsd_str), menu)
            act.setCheckable(True)
            act.setChecked(self._state.locked_zoom == z)
            act.triggered.connect(lambda _c=False, lvl=z: self._state.set_locked_zoom(lvl))
            menu.addAction(act)

        exec_menu(menu, self._lock_btn.mapToGlobal(pos))

    def _on_pin_clicked(self) -> None:
        self.dockModeToggled.emit(not self._docked)

    # ------------------------------------------------------------------
    # Floating drag & right-edge resize support (pure native geometry)
    # ------------------------------------------------------------------
    def _is_on_right_resize_edge(self, local_x: int) -> bool:
        return not self._docked and local_x >= max(0, self.width() - _RESIZE_EDGE_PX)

    def mousePressEvent(self, event: Any) -> None:  # noqa: N802
        if not self._docked and event.button() == MouseButton.LeftButton:
            pt = event_pos(event)
            if self._is_on_right_resize_edge(int(pt.x())):
                self._resizing_edge = True
                self._resize_start_global_x = event_global_pos(event).x()
                self._resize_start_width = self.width()
                self.setCursor(CursorShape.SizeHor)
                event.accept()
                return
            self._drag_origin = event_global_pos(event) - self.pos()
            self.setCursor(CursorShape.ClosedHand)
            event.accept()
            return
        super().mousePressEvent(event)

    def mouseMoveEvent(self, event: Any) -> None:  # noqa: N802
        if self._resizing_edge and not self._docked:
            dx = event_global_pos(event).x() - self._resize_start_global_x
            vp_w = self._viewport.width() if self._viewport is not None else 1400
            max_w = max(640, vp_w - self.x() - _HUD_MARGIN)
            min_w = min(max_w, max(640, self.minimumSizeHint().width(), self.minimumWidth()))
            new_w = max(min_w, min(max_w, self._resize_start_width + dx))
            self.resize(new_w, self.height())
            lay = self.layout()
            if lay is not None:
                lay.activate()
            event.accept()
            return

        if self._drag_origin is not None and not self._docked:
            target = self._clamp_to_viewport(event_global_pos(event) - self._drag_origin)
            self.move(target)
            event.accept()
            return

        if not self._docked:
            pt = event_pos(event)
            if self._is_on_right_resize_edge(int(pt.x())):
                self.setCursor(CursorShape.SizeHor)
            else:
                self.setCursor(CursorShape.Arrow)
        super().mouseMoveEvent(event)

    def mouseReleaseEvent(self, event: Any) -> None:  # noqa: N802
        if self._resizing_edge and event.button() == MouseButton.LeftButton:
            self._resizing_edge = False
            self.setCursor(CursorShape.Arrow)
            QSettings().setValue("gehi/hud_width", self.width())
            event.accept()
            return

        if self._drag_origin is not None and event.button() == MouseButton.LeftButton:
            self._drag_origin = None
            self.setCursor(CursorShape.Arrow)
            settings = QSettings()
            settings.setValue("gehi/hud_pos_x", self.x())
            settings.setValue("gehi/hud_pos_y", self.y())
            event.accept()
            return
        super().mouseReleaseEvent(event)

    def showEvent(self, event: Any) -> None:  # noqa: N802
        super().showEvent(event)
        # Defer one event-loop tick so post-polish stylesheet & DPI metrics settle cleanly
        self._post_show_timer.start(0)

    def enterEvent(self, event: Any) -> None:  # noqa: N802
        if not self._hovered:
            self._hovered = True
            if not self._docked:
                self._apply_theme()
        super().enterEvent(event)

    def leaveEvent(self, event: Any) -> None:  # noqa: N802
        if self._hovered and self._drag_origin is None and not self._resizing_edge:
            self._hovered = False
            self.setCursor(CursorShape.Arrow)
            if not self._docked:
                self._apply_theme()
        super().leaveEvent(event)

    def eventFilter(self, watched: Any, event: Any) -> bool:  # noqa: N802
        if watched is self._viewport and event.type() == EventType.Resize:
            if not self._docked and self.isVisible():
                self.position_floating()
        return super().eventFilter(watched, event)

    def changeEvent(self, event: Any) -> None:  # noqa: N802
        super().changeEvent(event)
        if not self._applying_theme and event.type() in (
            EventType.PaletteChange,
            EventType.ApplicationPaletteChange,
        ):
            self._apply_theme()
        elif event.type() == EventType.FontChange:
            self._sync_control_metrics()
            if not self._docked and self.isVisible():
                self.position_floating()

    def _apply_theme(self) -> None:
        if self._applying_theme:
            return
        self._applying_theme = True
        try:
            colors = derive_hud_colors(QApplication.palette())
            if self._docked:
                bg_alpha = 255
            elif self._hovered or self._drag_origin is not None or self._resizing_edge:
                bg_alpha = _FLOATING_ACTIVE_ALPHA
            else:
                bg_alpha = _FLOATING_IDLE_ALPHA

            surface = rgba_css(colors["surface"], bg_alpha)
            border = rgba_css(colors["border"])
            hover = rgba_css(colors["hover_bg"])
            pill_bg = rgba_css(colors["pill_bg"])
            radius = "0px" if self._docked else "6px"
            frame_border = "none" if self._docked else f"1px solid {border}"

            self.setStyleSheet(
                f"#GehiTimelineHud {{ background-color: {surface}; border: {frame_border}; border-radius: {radius}; }}"
                f"#GehiTimelineHud QToolButton {{ border: 1px solid transparent; border-radius: 3px; padding: 2px 4px; }}"
                f"#GehiTimelineHud QToolButton:hover {{ background-color: {hover}; border-color: {border}; }}"
                f"#GehiTimelineHud QToolButton:checked {{ background-color: {rgba_css(colors['highlight'], 42)}; border-color: {rgba_css(colors['highlight'], 180)}; }}"
                f"#GehiTimelineHud QComboBox {{ background-color: {pill_bg}; border: 1px solid {border}; border-radius: 3px; padding: 2px 6px; }}"
            )
            self._apply_lock_style()
            self._slider.update()
        finally:
            self._applying_theme = False

    def _apply_lock_style(self) -> None:
        colors = derive_hud_colors(QApplication.palette())
        if self._state.locked_zoom is not None and self._state.lock_suspended:
            warn = rgba_css(colors["status_warn"], 210)
            warn_bg = rgba_css(colors["status_warn"], 34)
            self._lock_btn.setStyleSheet(
                f"QToolButton {{ border: 1px solid {warn}; background-color: {warn_bg}; border-radius: 3px; padding: 2px 5px; }}"
            )
        else:
            self._lock_btn.setStyleSheet("")
