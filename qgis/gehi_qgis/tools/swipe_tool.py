"""Zero-lag A/B Swipe & Blink comparison overlay and controller for QgsMapCanvas.

Renders comparison imagery (Layer B) asynchronously into an offscreen ARGB32 QImage
whenever extent or Layer B changes, and paints the clipped comparison region at 60fps
with zero re-rendering while dragging the swipe divider or blinking with Space.
"""

from __future__ import annotations

import math
from typing import Any

from qgis.PyQt import QtCore, QtGui, QtWidgets
from qgis.PyQt.QtCore import QObject, QPointF, QRect, QRectF, QSize, QTimer, pyqtSignal
from qgis.PyQt.QtGui import QColor, QFontMetrics, QImage, QPainter, QPen

from ..compat import (
    Align,
    BrushStyle,
    EventType,
    MouseButton,
    PaletteRole,
    PenStyle,
    RenderHint,
    derive_hud_colors,
    event_pos,
    is_qt_alive,
)
from ..i18n import tr

try:
    from qgis.core import QgsMapRendererParallelJob, QgsMapSettings
    from qgis.gui import QgsMapCanvasItem
except Exception:  # pragma: no cover - fallback stub for headless non-QGIS checks
    QgsMapCanvasItem = object  # type: ignore[assignment,misc]
    QgsMapRendererParallelJob = None  # type: ignore[assignment]
    QgsMapSettings = None  # type: ignore[assignment]


def _scoped(owner: Any, scope_name: str, member: str) -> Any:
    scope = getattr(owner, scope_name, None)
    if scope is not None and hasattr(scope, member):
        return getattr(scope, member)
    return getattr(owner, member)


_CURSOR_SPLIT_H = _scoped(QtCore.Qt, "CursorShape", "SplitHCursor")
_CURSOR_SPLIT_V = _scoped(QtCore.Qt, "CursorShape", "SplitVCursor")
_KEY_SPACE = _scoped(QtCore.Qt, "Key", "Key_Space")
_EVENT_MOUSE_MOVE = _scoped(QtCore.QEvent, "Type", "MouseMove")
_EVENT_MOUSE_PRESS = _scoped(QtCore.QEvent, "Type", "MouseButtonPress")
_EVENT_MOUSE_RELEASE = _scoped(QtCore.QEvent, "Type", "MouseButtonRelease")
_EVENT_KEY_PRESS = _scoped(QtCore.QEvent, "Type", "KeyPress")
_IMAGE_FORMAT_ARGB32 = _scoped(QImage, "Format", "Format_ARGB32")

_DIVIDER_HIT_PX = 10
_HANDLE_HIT_PX = 14
_HANDLE_LONG_PX = 38
_HANDLE_SHORT_PX = 16
_BADGE_MARGIN_PX = 12
_BADGE_PAD_X = 8
_BADGE_PAD_Y = 4
_REFRESH_COALESCE_MS = 25

_SOURCE_BADGE_LABELS: dict[str, str] = {
    "google_historical": "Google",
    "google_default": "Google",
    "wayback": "Wayback",
}

# Keeps non-blocking cancelled QgsMapRendererParallelJob instances alive until `finished`
# so closing Swipe while network tiles hang never blocks the GUI thread or triggers C++ UAF.
_ORPHAN_CANCELLED_JOBS: list[Any] = []


def _drain_job_non_blocking(job: Any) -> None:
    if job is None:
        return
    if job not in _ORPHAN_CANCELLED_JOBS:
        _ORPHAN_CANCELLED_JOBS.append(job)

    def _release(j: Any = job) -> None:
        if j in _ORPHAN_CANCELLED_JOBS:
            _ORPHAN_CANCELLED_JOBS.remove(j)

    try:
        job.finished.connect(_release)
    except Exception:
        pass
    try:
        if hasattr(job, "cancelWithoutBlocking"):
            job.cancelWithoutBlocking()
        else:
            job.cancel()
    except Exception:
        _release(job)


def compute_swipe_clip_rect(
    width: int,
    height: int,
    ratio: float,
    orientation: str = "vertical",
) -> tuple[int, int, int, int]:
    """Computes the `(x, y, w, h)` clip rectangle for Layer B.

    - `"vertical"`: left region `0..x`
    - `"horizontal"`: top region `0..y`
    `ratio` is clamped to `[0.0, 1.0]`.
    """
    w = max(0, int(width))
    h = max(0, int(height))
    r = float(ratio) if math.isfinite(float(ratio)) else 0.5
    r = max(0.0, min(1.0, r))

    if orientation == "horizontal":
        split_y = max(0, min(h, int(round(h * r))))
        return (0, 0, w, split_y)

    split_x = max(0, min(w, int(round(w * r))))
    return (0, 0, split_x, h)


def format_swipe_badge(side: str, source: str, date_label: str) -> str:
    """Formats a concise plain-text badge label such as `A: Google 2024-06-01`."""
    side_clean = (side or "").strip()
    raw_source = (source or "").strip()
    source_clean = _SOURCE_BADGE_LABELS.get(raw_source, raw_source)
    date_clean = (date_label or "").strip()

    body = " ".join(part for part in (source_clean, date_clean) if part)
    if side_clean and body:
        return f"{side_clean}: {body}"
    return body or side_clean


class SwipeCanvasOverlay(QgsMapCanvasItem):  # type: ignore[misc]
    """QgsMapCanvasItem rendering an offscreen Layer B snapshot clipped by a draggable divider."""

    def __init__(
        self,
        canvas: Any,
        layer_b: Any | None = None,
        *,
        ratio: float = 0.5,
        orientation: str = "vertical",
        label_a: str = "",
        label_b: str = "",
    ) -> None:
        if QgsMapCanvasItem is not object:
            super().__init__(canvas)
        self._canvas = canvas
        self._layer_b: Any | None = layer_b
        self._ratio: float = max(0.0, min(1.0, float(ratio)))
        self._orientation: str = "horizontal" if orientation == "horizontal" else "vertical"
        self._blink_show_b: bool | None = None
        self._label_a: str = label_a
        self._label_b: str = label_b

        self._image: QImage | None = None
        self._active_job: Any | None = None
        self._cancelled_jobs: list[Any] = []
        self._render_gen: int = 0
        self._cleaned_up: bool = False

        if QgsMapCanvasItem is not object:
            try:
                self.setZValue(1000.0)
                self.setPos(0.0, 0.0)
            except Exception:
                pass

    @property
    def layer_b(self) -> Any | None:
        return self._layer_b

    @property
    def ratio(self) -> float:
        return self._ratio

    @property
    def orientation(self) -> str:
        return self._orientation

    @property
    def blink_show_b(self) -> bool | None:
        return self._blink_show_b

    @property
    def label_a(self) -> str:
        return self._label_a

    @property
    def label_b(self) -> str:
        return self._label_b

    def _canvas_size(self) -> tuple[int, int]:
        if self._canvas is None or not is_qt_alive(self._canvas):
            return (0, 0)
        try:
            vp = self._canvas.viewport()
            if vp is not None and is_qt_alive(vp):
                return (max(0, int(vp.width())), max(0, int(vp.height())))
        except Exception:
            pass
        try:
            return (max(0, int(self._canvas.width())), max(0, int(self._canvas.height())))
        except Exception:
            return (0, 0)

    def _request_repaint(self) -> None:
        if self._cleaned_up:
            return
        if QgsMapCanvasItem is not object:
            try:
                self.update()
            except Exception:
                pass
        if self._canvas is not None and is_qt_alive(self._canvas):
            try:
                vp = self._canvas.viewport()
                if vp is not None and is_qt_alive(vp):
                    vp.update()
            except Exception:
                pass

    def boundingRect(self) -> QRectF:  # noqa: N802
        w, h = self._canvas_size()
        return QRectF(0.0, 0.0, float(w), float(h))

    def updatePosition(self) -> None:  # noqa: N802
        if self._cleaned_up or QgsMapCanvasItem is object:
            return
        try:
            self.prepareGeometryChange()
            self.setPos(0.0, 0.0)
            self.update()
        except Exception:
            pass

    def set_layer_b(self, layer_b: Any | None) -> None:
        self._layer_b = layer_b
        self.refresh_image()

    def set_ratio(self, ratio: float) -> None:
        clamped = max(0.0, min(1.0, float(ratio))) if math.isfinite(float(ratio)) else 0.5
        if abs(clamped - self._ratio) < 1e-6:
            return
        self._ratio = clamped
        self._request_repaint()

    def set_orientation(self, orientation: str) -> None:
        norm = "horizontal" if orientation == "horizontal" else "vertical"
        if norm == self._orientation:
            return
        self._orientation = norm
        self._request_repaint()

    def set_blink(self, show_b: bool | None) -> None:
        if show_b is self._blink_show_b:
            return
        self._blink_show_b = show_b
        self._request_repaint()

    def set_labels(self, label_a: str, label_b: str) -> None:
        self._label_a = label_a
        self._label_b = label_b
        self._request_repaint()

    def _cancel_active_job(self, *, wait: bool = False) -> None:
        job = self._active_job
        self._active_job = None
        if job is None:
            return
        if wait:
            try:
                job.cancel()
            except Exception:
                pass
            return

        self._cancelled_jobs.append(job)

        def _release_cancelled(j: Any = job) -> None:
            if j in self._cancelled_jobs:
                self._cancelled_jobs.remove(j)

        try:
            job.finished.connect(_release_cancelled)
        except Exception:
            pass
        try:
            if hasattr(job, "cancelWithoutBlocking"):
                job.cancelWithoutBlocking()
            else:
                job.cancel()
        except Exception:
            pass

    def refresh_image(self) -> None:
        """Asynchronously renders `layer_b` into an offscreen transparent ARGB32 QImage."""
        if self._cleaned_up:
            return
        self._render_gen += 1
        gen = self._render_gen
        self._cancel_active_job(wait=False)

        if (
            self._layer_b is None
            or not is_qt_alive(self._layer_b)
            or self._canvas is None
            or not is_qt_alive(self._canvas)
            or QgsMapRendererParallelJob is None
            or QgsMapSettings is None
        ):
            self._image = None
            self._request_repaint()
            return

        try:
            if not self._layer_b.isValid():
                self._image = None
                self._request_repaint()
                return
        except Exception:
            self._image = None
            self._request_repaint()
            return

        w, h = self._canvas_size()
        if w <= 0 or h <= 0:
            return

        try:
            settings = QgsMapSettings(self._canvas.mapSettings())
        except Exception:
            return

        out_size = settings.outputSize()
        if out_size.width() <= 0 or out_size.height() <= 0:
            settings.setOutputSize(QSize(w, h))

        settings.setLayers([self._layer_b])
        settings.setBackgroundColor(QColor(0, 0, 0, 0))
        if hasattr(settings, "hasValidSettings") and not settings.hasValidSettings():
            return

        job = QgsMapRendererParallelJob(settings)
        self._active_job = job
        job.finished.connect(lambda j=job, g=gen: self._on_render_finished(j, g))
        job.start()

    def _on_render_finished(self, job: Any, gen: int) -> None:
        if job in self._cancelled_jobs:
            self._cancelled_jobs.remove(job)
            return
        if self._active_job is job:
            self._active_job = None
        if self._cleaned_up or gen != self._render_gen:
            return

        try:
            img = job.renderedImage()
        except Exception:
            return

        if img is not None and not img.isNull():
            if img.format() != _IMAGE_FORMAT_ARGB32:
                img = img.convertToFormat(_IMAGE_FORMAT_ARGB32)
            self._image = img
        self._request_repaint()

    def _active_palette(self) -> QtGui.QPalette:
        if self._canvas is not None and is_qt_alive(self._canvas):
            try:
                return self._canvas.palette()
            except Exception:
                pass
        app = QtWidgets.QApplication.instance()
        if app is not None:
            return app.palette()
        return QtGui.QPalette()

    def paint(
        self,
        painter: QPainter,
        option: Any = None,  # noqa: ARG002
        widget: Any = None,  # noqa: ARG002
    ) -> None:
        if self._cleaned_up or painter is None:
            return
        w, h = self._canvas_size()
        if w <= 0 or h <= 0:
            return

        palette = self._active_palette()
        colors = derive_hud_colors(palette)
        highlight = QColor(palette.color(PaletteRole.Highlight))
        contrast = QColor(colors["surface"])
        contrast.setAlpha(210)

        if self._blink_show_b is True:
            clip = (0, 0, w, h)
        elif self._blink_show_b is False:
            clip = (0, 0, 0, 0)
        else:
            clip = compute_swipe_clip_rect(w, h, self._ratio, self._orientation)

        painter.save()
        try:
            # 1. Paint clipped Layer B image without re-rendering
            if self._image is not None and not self._image.isNull() and clip[2] > 0 and clip[3] > 0:
                painter.save()
                painter.setClipRect(QRect(*clip))
                painter.drawImage(QRectF(0.0, 0.0, float(w), float(h)), self._image)
                painter.restore()

            painter.setRenderHint(RenderHint.Antialiasing, True)

            # 2. Paint divider line and minimal center handle pill when in swipe mode
            if self._blink_show_b is None:
                self._paint_divider(painter, w, h, clip, highlight, contrast, colors)

            # 3. Paint compact corner badges for A / B
            self._paint_badges(painter, w, h, highlight, colors)
        finally:
            painter.restore()

    def _paint_divider(
        self,
        painter: QPainter,
        w: int,
        h: int,
        clip: tuple[int, int, int, int],
        highlight: QColor,
        contrast: QColor,
        colors: dict[str, QColor],
    ) -> None:
        outer_pen = QPen(contrast, 4.0, PenStyle.SolidLine)
        inner_pen = QPen(highlight, 2.0, PenStyle.SolidLine)
        grip_color = QColor(colors["text"])
        grip_color.setAlpha(185)
        grip_pen = QPen(grip_color, 1.3, PenStyle.SolidLine)

        if self._orientation == "horizontal":
            div_y = float(clip[3])
            painter.setPen(outer_pen)
            painter.drawLine(QPointF(0.0, div_y), QPointF(float(w), div_y))
            painter.setPen(inner_pen)
            painter.drawLine(QPointF(0.0, div_y), QPointF(float(w), div_y))

            cx = w * 0.5
            pill_rect = QRectF(
                cx - _HANDLE_LONG_PX * 0.5,
                div_y - _HANDLE_SHORT_PX * 0.5,
                float(_HANDLE_LONG_PX),
                float(_HANDLE_SHORT_PX),
            )
            painter.setPen(QPen(highlight, 1.5, PenStyle.SolidLine))
            painter.setBrush(colors["surface"])
            painter.drawRoundedRect(pill_rect, _HANDLE_SHORT_PX * 0.5, _HANDLE_SHORT_PX * 0.5)

            painter.setPen(grip_pen)
            for dx in (-6.0, 0.0, 6.0):
                painter.drawLine(QPointF(cx + dx, div_y - 3.5), QPointF(cx + dx, div_y + 3.5))
        else:
            div_x = float(clip[2])
            painter.setPen(outer_pen)
            painter.drawLine(QPointF(div_x, 0.0), QPointF(div_x, float(h)))
            painter.setPen(inner_pen)
            painter.drawLine(QPointF(div_x, 0.0), QPointF(div_x, float(h)))

            cy = h * 0.5
            pill_rect = QRectF(
                div_x - _HANDLE_SHORT_PX * 0.5,
                cy - _HANDLE_LONG_PX * 0.5,
                float(_HANDLE_SHORT_PX),
                float(_HANDLE_LONG_PX),
            )
            painter.setPen(QPen(highlight, 1.5, PenStyle.SolidLine))
            painter.setBrush(colors["surface"])
            painter.drawRoundedRect(pill_rect, _HANDLE_SHORT_PX * 0.5, _HANDLE_SHORT_PX * 0.5)

            painter.setPen(grip_pen)
            for dy in (-6.0, 0.0, 6.0):
                painter.drawLine(QPointF(div_x - 3.5, cy + dy), QPointF(div_x + 3.5, cy + dy))

    def _paint_badges(
        self,
        painter: QPainter,
        w: int,
        h: int,
        highlight: QColor,
        colors: dict[str, QColor],
    ) -> None:
        if w < 140 or h < 64:
            return

        text_b = self._label_b or tr("Compare B")
        text_a = self._label_a or tr("Active A")

        font = painter.font()
        if font.pointSize() > 0:
            font.setPointSize(max(8, font.pointSize() - 1))
        painter.setFont(font)
        fm = QFontMetrics(font)

        show_b_badge = self._blink_show_b is not False and bool(text_b)
        show_a_badge = self._blink_show_b is not True and bool(text_a)

        max_badge_w = max(80, int(w * 0.44))

        def _draw_badge(text: str, x: float, y: float, emphasized: bool) -> None:
            elided = fm.elidedText(text, _scoped(QtCore.Qt, "TextElideMode", "ElideRight"), max_badge_w)
            tw = fm.horizontalAdvance(elided) if hasattr(fm, "horizontalAdvance") else fm.width(elided)
            th = fm.height()
            rect = QRectF(
                x,
                y,
                float(tw + _BADGE_PAD_X * 2),
                float(th + _BADGE_PAD_Y * 2),
            )
            bg = QColor(colors["surface"])
            bg.setAlpha(220)
            border_color = highlight if emphasized else colors["border"]
            painter.setPen(QPen(border_color, 1.2 if emphasized else 1.0, PenStyle.SolidLine))
            painter.setBrush(bg)
            painter.drawRoundedRect(rect, 4.0, 4.0)
            painter.setBrush(BrushStyle.NoBrush)
            painter.setPen(colors["text"])
            painter.drawText(rect, Align.Center, elided)

        if show_b_badge:
            _draw_badge(
                text_b,
                float(_BADGE_MARGIN_PX),
                float(_BADGE_MARGIN_PX),
                emphasized=self._blink_show_b is True,
            )

        if show_a_badge:
            elided_a = fm.elidedText(text_a, _scoped(QtCore.Qt, "TextElideMode", "ElideRight"), max_badge_w)
            tw_a = fm.horizontalAdvance(elided_a) if hasattr(fm, "horizontalAdvance") else fm.width(elided_a)
            th_a = fm.height()
            badge_w_a = float(tw_a + _BADGE_PAD_X * 2)
            badge_h_a = float(th_a + _BADGE_PAD_Y * 2)
            if self._orientation == "horizontal" and self._blink_show_b is None:
                ax = float(_BADGE_MARGIN_PX)
                ay = float(max(_BADGE_MARGIN_PX, h - _BADGE_MARGIN_PX - int(badge_h_a)))
            else:
                ax = float(max(_BADGE_MARGIN_PX, w - _BADGE_MARGIN_PX - int(badge_w_a)))
                ay = float(_BADGE_MARGIN_PX)
            _draw_badge(
                text_a,
                ax,
                ay,
                emphasized=self._blink_show_b is False,
            )

    def cleanup(self) -> None:
        self._cleaned_up = True
        active = self._active_job
        self._active_job = None
        if active is not None:
            _drain_job_non_blocking(active)
        for job in list(self._cancelled_jobs):
            _drain_job_non_blocking(job)
        self._cancelled_jobs.clear()
        self._image = None
        self._layer_b = None

        if QgsMapCanvasItem is not object:
            try:
                scene = self.scene()
                if scene is not None:
                    scene.removeItem(self)
            except Exception:
                pass


class SwipeController(QObject):
    """Non-intrusive A/B Swipe & Blink controller installed over `QgsMapCanvas`.

    Uses a viewport event filter rather than replacing the active `QgsMapTool`,
    allowing normal map panning, zooming, and identify clicks anywhere outside
    the ±10px swipe divider handle while supporting Space-bar blink toggling.
    """

    activeChanged = pyqtSignal(bool)
    ratioChanged = pyqtSignal(float)
    orientationChanged = pyqtSignal(str)

    def __init__(self, canvas: Any, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self._canvas = canvas
        self._overlay: SwipeCanvasOverlay | None = None
        self._layer_b: Any | None = None
        self._label_a: str = ""
        self._label_b: str = ""

        self._active: bool = False
        self._ratio: float = 0.5
        self._orientation: str = "vertical"
        self._blink_show_b: bool | None = None

        self._dragging: bool = False
        self._cursor_overridden: bool = False
        self._filter_installed: bool = False
        self._canvas_filter_installed: bool = False
        self._canvas_connected: bool = False

        self._refresh_timer = QTimer(self)
        self._refresh_timer.setSingleShot(True)
        self._refresh_timer.setInterval(_REFRESH_COALESCE_MS)
        self._refresh_timer.timeout.connect(self._do_scheduled_refresh)

    def is_active(self) -> bool:
        return self._active

    def ratio(self) -> float:
        return self._ratio

    def orientation(self) -> str:
        return self._orientation

    def blink_state(self) -> bool | None:
        return self._blink_show_b

    def start(
        self,
        layer_b: Any,
        label_a: str = "",
        label_b: str = "",
    ) -> None:
        """Activates (or updates) A/B swipe comparison against `layer_b`."""
        self._layer_b = layer_b
        self._label_a = label_a
        self._label_b = label_b
        self._blink_show_b = None
        self._dragging = False

        if self._overlay is None and self._canvas is not None and is_qt_alive(self._canvas):
            self._overlay = SwipeCanvasOverlay(
                self._canvas,
                layer_b=layer_b,
                ratio=self._ratio,
                orientation=self._orientation,
                label_a=self._label_a,
                label_b=self._label_b,
            )
        elif self._overlay is not None:
            self._overlay.set_labels(self._label_a, self._label_b)
            self._overlay.set_blink(None)
            self._overlay.set_ratio(self._ratio)
            self._overlay.set_orientation(self._orientation)
            self._overlay.set_layer_b(layer_b)

        self._install_hooks()

        if self._overlay is not None:
            self._overlay.updatePosition()
            if hasattr(self._overlay, "show"):
                try:
                    self._overlay.show()
                except Exception:
                    pass
            self._overlay.refresh_image()

        if not self._active:
            self._active = True
            self.activeChanged.emit(True)

    def update_layer_b(self, layer_b: Any, label_b: str | None = None) -> None:
        """Replaces comparison Layer B while keeping current split ratio & orientation."""
        self._layer_b = layer_b
        if label_b is not None:
            self._label_b = label_b
        if self._overlay is not None:
            self._overlay.set_labels(self._label_a, self._label_b)
            self._overlay.set_layer_b(layer_b)

    def update_label_a(self, label_a: str) -> None:
        """Updates Layer A's corner badge without re-rendering Layer B."""
        self._label_a = label_a
        if self._overlay is not None:
            self._overlay.set_labels(self._label_a, self._label_b)

    def set_ratio(self, ratio: float) -> None:
        clamped = max(0.0, min(1.0, float(ratio))) if math.isfinite(float(ratio)) else 0.5
        if abs(clamped - self._ratio) < 1e-6:
            return
        self._ratio = clamped
        if self._overlay is not None:
            self._overlay.set_ratio(clamped)
        self.ratioChanged.emit(clamped)

    def set_orientation(self, orientation: str) -> None:
        norm = "horizontal" if orientation == "horizontal" else "vertical"
        if norm == self._orientation:
            return
        self._orientation = norm
        if self._overlay is not None:
            self._overlay.set_orientation(norm)
        self._restore_cursor()
        self.orientationChanged.emit(norm)

    def toggle_orientation(self) -> str:
        """Switches between vertical (left/right) and horizontal (top/bottom) swipe."""
        next_ori = "horizontal" if self._orientation == "vertical" else "vertical"
        self.set_orientation(next_ori)
        return self._orientation

    def set_blink(self, show_b: bool | None) -> None:
        self._blink_show_b = show_b
        if show_b is not None:
            self._dragging = False
            self._restore_cursor()
        if self._overlay is not None:
            self._overlay.set_blink(show_b)

    def toggle_blink(self) -> bool | None:
        """Cycles blink state: Split (`None`) -> 100% B (`True`) -> 100% A (`False`) -> Split (`None`)."""
        if self._blink_show_b is None:
            next_state: bool | None = True
        elif self._blink_show_b is True:
            next_state = False
        else:
            next_state = None
        self.set_blink(next_state)
        return self._blink_show_b

    def refresh(self) -> None:
        if self._active and self._overlay is not None:
            self._overlay.refresh_image()

    def stop(self) -> None:
        """Deactivates swipe comparison and cleans up canvas overlay and event filters."""
        self._refresh_timer.stop()
        self._dragging = False
        self._blink_show_b = None
        self._restore_cursor()
        self._uninstall_hooks()

        if self._overlay is not None:
            self._overlay.cleanup()
            self._overlay = None
        self._layer_b = None

        if self._active:
            self._active = False
            self.activeChanged.emit(False)

    def cleanup(self) -> None:
        self.stop()

    def _viewport(self) -> Any | None:
        if self._canvas is None or not is_qt_alive(self._canvas):
            return None
        try:
            vp = self._canvas.viewport()
            if vp is not None and is_qt_alive(vp):
                return vp
        except Exception:
            pass
        return None

    def _install_hooks(self) -> None:
        vp = self._viewport()
        if vp is not None and not self._filter_installed:
            try:
                vp.installEventFilter(self)
                vp.setMouseTracking(True)
                self._filter_installed = True
            except Exception:
                pass

        if self._canvas is not None and is_qt_alive(self._canvas):
            if not self._canvas_filter_installed and self._canvas is not vp:
                try:
                    self._canvas.installEventFilter(self)
                    self._canvas_filter_installed = True
                except Exception:
                    pass

            if not self._canvas_connected:
                for sig_name in ("extentsChanged", "destinationCrsChanged", "rotationChanged"):
                    sig = getattr(self._canvas, sig_name, None)
                    if sig is not None:
                        try:
                            sig.connect(self._schedule_refresh)
                        except Exception:
                            pass
                self._canvas_connected = True

    def _uninstall_hooks(self) -> None:
        vp = self._viewport()
        if vp is not None and self._filter_installed:
            try:
                vp.removeEventFilter(self)
            except Exception:
                pass
        self._filter_installed = False

        if self._canvas is not None and is_qt_alive(self._canvas):
            if self._canvas_filter_installed:
                try:
                    self._canvas.removeEventFilter(self)
                except Exception:
                    pass
            if self._canvas_connected:
                for sig_name in ("extentsChanged", "destinationCrsChanged", "rotationChanged"):
                    sig = getattr(self._canvas, sig_name, None)
                    if sig is not None:
                        try:
                            sig.disconnect(self._schedule_refresh)
                        except Exception:
                            pass
        self._canvas_filter_installed = False
        self._canvas_connected = False

    def _schedule_refresh(self, *_args: Any) -> None:
        if not self._active or self._overlay is None:
            return
        self._overlay.updatePosition()
        self._refresh_timer.start()

    def _do_scheduled_refresh(self) -> None:
        if not self._active or self._overlay is None:
            return
        self._overlay.updatePosition()
        self._overlay.refresh_image()

    def _is_near_divider(self, x: int, y: int, width: int, height: int) -> bool:
        if self._blink_show_b is not None or width <= 0 or height <= 0:
            return False
        _, _, cw, ch = compute_swipe_clip_rect(width, height, self._ratio, self._orientation)
        if self._orientation == "horizontal":
            div_y = ch
            if abs(y - div_y) <= _DIVIDER_HIT_PX:
                return True
            cx = width * 0.5
            return abs(x - cx) <= _HANDLE_LONG_PX * 0.5 + 4 and abs(y - div_y) <= _HANDLE_HIT_PX
        div_x = cw
        if abs(x - div_x) <= _DIVIDER_HIT_PX:
            return True
        cy = height * 0.5
        return abs(y - cy) <= _HANDLE_LONG_PX * 0.5 + 4 and abs(x - div_x) <= _HANDLE_HIT_PX

    def _ratio_from_pos(self, x: int, y: int, width: int, height: int) -> float:
        if self._orientation == "horizontal":
            if height <= 0:
                return self._ratio
            return max(0.0, min(1.0, float(y) / float(height)))
        if width <= 0:
            return self._ratio
        return max(0.0, min(1.0, float(x) / float(width)))

    def _apply_split_cursor(self) -> None:
        vp = self._viewport()
        if vp is None:
            return
        cursor = _CURSOR_SPLIT_V if self._orientation == "horizontal" else _CURSOR_SPLIT_H
        try:
            vp.setCursor(cursor)
            self._cursor_overridden = True
        except Exception:
            pass

    def _restore_cursor(self) -> None:
        if not self._cursor_overridden:
            return
        self._cursor_overridden = False
        vp = self._viewport()
        if vp is not None:
            try:
                vp.unsetCursor()
            except Exception:
                pass

    def eventFilter(self, obj: Any, event: Any) -> bool:  # noqa: N802
        if not self._active or event is None:
            return False

        etype = event.type()

        if etype == _EVENT_KEY_PRESS:
            if event.key() == _KEY_SPACE and not event.isAutoRepeat():
                self.toggle_blink()
                return True
            return False

        vp = self._viewport()
        if vp is None or obj is not vp:
            return False

        if etype == EventType.Resize:
            self._schedule_refresh()
            return False

        if etype == EventType.Leave:
            if not self._dragging:
                self._restore_cursor()
            return False

        w = int(vp.width())
        h = int(vp.height())

        if etype == _EVENT_MOUSE_PRESS:
            if event.button() == MouseButton.LeftButton:
                pt = event_pos(event)
                if self._is_near_divider(pt.x(), pt.y(), w, h):
                    self._dragging = True
                    self._apply_split_cursor()
                    self.set_ratio(self._ratio_from_pos(pt.x(), pt.y(), w, h))
                    return True
            return False

        if etype == _EVENT_MOUSE_MOVE:
            pt = event_pos(event)
            if self._dragging:
                self.set_ratio(self._ratio_from_pos(pt.x(), pt.y(), w, h))
                return True
            if self._is_near_divider(pt.x(), pt.y(), w, h):
                self._apply_split_cursor()
            else:
                self._restore_cursor()
            return False

        if etype == _EVENT_MOUSE_RELEASE:
            if self._dragging and event.button() == MouseButton.LeftButton:
                self._dragging = False
                pt = event_pos(event)
                if self._is_near_divider(pt.x(), pt.y(), w, h):
                    self._apply_split_cursor()
                else:
                    self._restore_cursor()
                return True
            return False

        return False
