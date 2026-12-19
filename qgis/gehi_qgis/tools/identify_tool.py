"""Tile Identify QgsMapTool with click-point marker, tile-bounds RubberBand, and Alt-hover readout."""

from __future__ import annotations

import math
from typing import Any

from qgis.PyQt.QtCore import QTimer, pyqtSignal
from qgis.PyQt.QtGui import QColor

from ..compat import CursorShape, Key, KeyboardModifier, MouseButton
from ..core.layer_controller import LayerController
from ..core.state import IdentifyResult, PluginState, resolution_to_xyz_zoom
from ..i18n import tr

try:
    from qgis.core import (
        QgsCoordinateReferenceSystem,
        QgsCoordinateTransform,
        QgsGeometry,
        QgsPointXY,
        QgsProject,
        QgsRectangle,
        QgsWkbTypes,
    )
    from qgis.gui import QgsMapTool, QgsRubberBand, QgsVertexMarker
except Exception:  # pragma: no cover - fallback stub for headless non-QGIS import checks
    QgsMapTool = object  # type: ignore[assignment,misc]
    QgsRubberBand = None  # type: ignore[assignment]
    QgsVertexMarker = None  # type: ignore[assignment]
    QgsCoordinateReferenceSystem = None  # type: ignore[assignment]
    QgsCoordinateTransform = None  # type: ignore[assignment]
    QgsGeometry = None  # type: ignore[assignment]
    QgsPointXY = None  # type: ignore[assignment]
    QgsProject = None  # type: ignore[assignment]
    QgsRectangle = None  # type: ignore[assignment]
    QgsWkbTypes = None  # type: ignore[assignment]

_HOVER_THROTTLE_MS = 80


def _polygon_geometry_type() -> Any:
    if QgsWkbTypes is None:
        return None
    if hasattr(QgsWkbTypes, "PolygonGeometry"):
        return QgsWkbTypes.PolygonGeometry
    geom_type = getattr(QgsWkbTypes, "GeometryType", None)
    if geom_type is not None and hasattr(geom_type, "PolygonGeometry"):
        return geom_type.PolygonGeometry
    return 2


def _vertex_cross_icon() -> Any:
    if QgsVertexMarker is None:
        return 2
    if hasattr(QgsVertexMarker, "ICON_CROSS"):
        return QgsVertexMarker.ICON_CROSS
    icon_type = getattr(QgsVertexMarker, "IconType", None)
    if icon_type is not None and hasattr(icon_type, "ICON_CROSS"):
        return icon_type.ICON_CROSS
    return 2


class TileIdentifyTool(QgsMapTool):  # type: ignore[misc]
    """Interactive map canvas probe for inspecting historical tile metadata & footprints."""

    pointClicked = pyqtSignal(float, float, int)  # (lon, lat, ground_zoom)
    pointHovered = pyqtSignal(float, float, int)  # (lon, lat, ground_zoom)
    toolDeactivated = pyqtSignal()

    def __init__(
        self,
        iface: Any,
        state: PluginState,
        layer_controller: LayerController,
    ) -> None:
        canvas = iface.mapCanvas()
        super().__init__(canvas)
        self._iface = iface
        self._canvas = canvas
        self._state = state
        self._layers = layer_controller
        self.setCursor(CursorShape.Cross)

        self._rubber_band: Any | None = None
        if QgsRubberBand is not None:
            rb = QgsRubberBand(canvas, _polygon_geometry_type())
            rb.setStrokeColor(QColor(110, 151, 196, 225))
            rb.setFillColor(QColor(110, 151, 196, 48))
            rb.setWidth(2)
            rb.hide()
            self._rubber_band = rb

        self._click_marker: Any | None = None
        if QgsVertexMarker is not None:
            marker = QgsVertexMarker(canvas)
            marker.setColor(QColor(230, 184, 77, 240))
            marker.setIconSize(10)
            marker.setIconType(_vertex_cross_icon())
            marker.setPenWidth(2)
            marker.hide()
            self._click_marker = marker

        self._pending_hover: tuple[float, float, int] | None = None
        self._hover_timer = QTimer(self)
        self._hover_timer.setSingleShot(True)
        self._hover_timer.setInterval(_HOVER_THROTTLE_MS)
        self._hover_timer.timeout.connect(self._flush_hover)

    def cleanup(self) -> None:
        self._hover_timer.stop()
        self.clear_highlight()
        if self._rubber_band is not None:
            try:
                self._canvas.scene().removeItem(self._rubber_band)
            except Exception:
                pass
            self._rubber_band = None
        if self._click_marker is not None:
            try:
                self._canvas.scene().removeItem(self._click_marker)
            except Exception:
                pass
            self._click_marker = None

    def clear_highlight(self, *, keep_point: bool = False) -> None:
        if self._rubber_band is not None:
            try:
                self._rubber_band.reset(_polygon_geometry_type())
                self._rubber_band.hide()
            except Exception:
                pass
        if not keep_point and self._click_marker is not None:
            try:
                self._click_marker.hide()
            except Exception:
                pass

    def deactivate(self) -> None:
        self._hover_timer.stop()
        self._pending_hover = None
        self.clear_highlight(keep_point=False)
        try:
            super().deactivate()
        except Exception:
            pass
        self.toolDeactivated.emit()

    def _map_point_to_wgs84_and_zoom(self, map_pt: Any) -> tuple[float, float, int] | None:
        if QgsCoordinateReferenceSystem is None or QgsProject is None:
            return None
        src_crs = self._canvas.mapSettings().destinationCrs()
        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        merc = QgsCoordinateReferenceSystem("EPSG:3857")
        ctx = QgsProject.instance().transformContext()

        try:
            if src_crs.isValid() and src_crs != wgs84:
                tx = QgsCoordinateTransform(src_crs, wgs84, ctx)
                pt_4326 = tx.transform(map_pt)
            else:
                pt_4326 = map_pt
        except Exception:
            return None

        lon = float(pt_4326.x())
        lat = float(pt_4326.y())
        if not (math.isfinite(lon) and math.isfinite(lat)) or abs(lon) > 180.0 or abs(lat) > 90.0:
            return None

        mpp_3857 = float(self._canvas.mapUnitsPerPixel())
        try:
            if src_crs.isValid() and src_crs != merc:
                extent = self._canvas.extent()
                tx_m = QgsCoordinateTransform(src_crs, merc, ctx)
                ext_m = tx_m.transformBoundingBox(extent)
                mpp_3857 = ext_m.width() / float(max(1, self._canvas.width()))
        except Exception:
            pass

        zoom = resolution_to_xyz_zoom(mpp_3857)
        return lon, lat, zoom

    def canvasReleaseEvent(self, event: Any) -> None:  # noqa: N802
        if event.button() != MouseButton.LeftButton:
            return
        map_pt = self.toMapCoordinates(event.pos())
        converted = self._map_point_to_wgs84_and_zoom(map_pt)
        if converted is None:
            return
        lon, lat, zoom = converted
        self.pointClicked.emit(lon, lat, zoom)

    def canvasMoveEvent(self, event: Any) -> None:  # noqa: N802
        modifiers = event.modifiers()
        if not (modifiers & KeyboardModifier.AltModifier):
            return
        map_pt = self.toMapCoordinates(event.pos())
        converted = self._map_point_to_wgs84_and_zoom(map_pt)
        if converted is None:
            return
        self._pending_hover = converted
        if not self._hover_timer.isActive():
            self._hover_timer.start()

    def keyPressEvent(self, event: Any) -> None:  # noqa: N802
        if event.key() == Key.Escape:
            self.clear_highlight(keep_point=False)
            event.accept()
            return
        try:
            super().keyPressEvent(event)
        except Exception:
            pass

    def _flush_hover(self) -> None:
        if self._pending_hover is None:
            return
        lon, lat, zoom = self._pending_hover
        self._pending_hover = None
        self.pointHovered.emit(lon, lat, zoom)

    def show_click_point(self, lon: float, lat: float) -> None:
        """Displays a lightweight crosshair marker at the clicked WGS84 coordinate."""
        if (
            self._click_marker is None
            or QgsCoordinateReferenceSystem is None
            or QgsPointXY is None
            or QgsProject is None
        ):
            return
        if not (math.isfinite(lon) and math.isfinite(lat)):
            return

        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        dst_crs = self._canvas.mapSettings().destinationCrs()
        ctx = QgsProject.instance().transformContext()
        pt = QgsPointXY(lon, lat)
        try:
            if dst_crs.isValid() and dst_crs != wgs84:
                tx = QgsCoordinateTransform(wgs84, dst_crs, ctx)
                pt = tx.transform(pt)
        except Exception:
            return

        self._click_marker.setCenter(pt)
        self._click_marker.show()

    def highlight_tile_bounds(self, bounds: tuple[float, float, float, float] | None) -> None:
        """Draws a translucent rectangle on the map canvas matching the resolved tile footprint."""
        if self._rubber_band is None or bounds is None or QgsCoordinateReferenceSystem is None:
            self.clear_highlight(keep_point=True)
            return

        west, south, east, north = bounds
        if not all(math.isfinite(v) for v in (west, south, east, north)):
            self.clear_highlight(keep_point=True)
            return

        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        dst_crs = self._canvas.mapSettings().destinationCrs()
        ctx = QgsProject.instance().transformContext()

        ring = [
            QgsPointXY(west, south),
            QgsPointXY(east, south),
            QgsPointXY(east, north),
            QgsPointXY(west, north),
            QgsPointXY(west, south),
        ]
        geom = QgsGeometry.fromPolygonXY([ring])
        try:
            if dst_crs.isValid() and dst_crs != wgs84:
                tx = QgsCoordinateTransform(wgs84, dst_crs, ctx)
                geom.transform(tx)
        except Exception:
            self.clear_highlight(keep_point=True)
            return

        self._rubber_band.reset(_polygon_geometry_type())
        self._rubber_band.setToGeometry(geom, None)
        self._rubber_band.show()

    def show_hover_status(self, result: IdentifyResult) -> None:
        """Displays a concise single-line readout in the QGIS main window status bar."""
        if self._iface is None:
            return
        sb = self._iface.mainWindow().statusBar()
        if sb is None:
            return
        if not result.found:
            sb.showMessage(tr("No tile found at this location"), 2500)
            return
        date_str = result.actual_date or (
            tr("Base layer") if result.is_default_layer else tr("Unknown")
        )
        zoom = result.got_level if result.got_level is not None else result.effective_zoom
        provider = (result.copyright or result.item_title or "").strip()
        if provider:
            msg = tr(
                "Date: {date} | Z{zoom} | {provider}",
                date=date_str,
                zoom=zoom,
                provider=provider,
            )
        else:
            msg = tr("Date: {date} | Z{zoom}", date=date_str, zoom=zoom)
        sb.showMessage(msg, 3500)
