"""WMTS 512px / XYZ 256px QGIS layer orchestration, double-buffered date switching,
debounced viewport prefetch, and `.qgz` project persistence/reconnection.
"""

from __future__ import annotations

import math
from typing import Any
from urllib.parse import quote, urlencode

from qgis.PyQt.QtCore import QObject, QTimer, pyqtSignal

from ..i18n import tr
from .api_client import GehiApiClient
from .state import (
    ZOOM_LOCK_MAX_DELTA,
    LayerSpec,
    PluginState,
    ServerInfo,
    resolution_to_xyz_zoom,
)

try:
    from qgis.core import (
        QgsCoordinateReferenceSystem,
        QgsCoordinateTransform,
        QgsMapLayer,
        QgsPointXY,
        QgsProject,
        QgsRasterLayer,
        QgsRectangle,
    )
except Exception:  # pragma: no cover - allows offline URI tests outside QGIS
    QgsCoordinateReferenceSystem = None  # type: ignore[assignment]
    QgsCoordinateTransform = None  # type: ignore[assignment]
    QgsMapLayer = None  # type: ignore[assignment]
    QgsPointXY = None  # type: ignore[assignment]
    QgsProject = None  # type: ignore[assignment]
    QgsRasterLayer = None  # type: ignore[assignment]
    QgsRectangle = None  # type: ignore[assignment]

SPEC_PROPERTY_KEY = "gehi/spec"
ROLE_PROPERTY_KEY = "gehi/role"
ROLE_ACTIVE = "active"
ROLE_SNAPSHOT = "snapshot"

_VIEWPORT_DEBOUNCE_MS = 100
_STAGING_TIMEOUT_MS = 1500
_DATES_SHIFT_THRESHOLD = 0.25


def source_display_label(source: str) -> str:
    if source == "google_default":
        return tr("Google Latest")
    if source == "wayback":
        return tr("Esri Wayback")
    return tr("Google Historical")


def format_layer_name(spec: LayerSpec) -> str:
    src_label = source_display_label(spec.source)
    date_label = spec.display_date or (
        tr("Latest") if spec.date == "latest" else spec.date
    )
    if spec.is_snapshot:
        return tr("GEHi Snapshot - {source} [{date}]", source=src_label, date=date_label)
    return tr("GEHi - {source} [{date}]", source=src_label, date=date_label)


def _common_tile_query(spec: LayerSpec, token: str | None) -> list[tuple[str, str]]:
    pairs: list[tuple[str, str]] = [
        ("policy", spec.policy),
        ("fallback", str(spec.fallback)),
        ("default_fallback", "true" if spec.default_fallback else "false"),
        ("quality", str(spec.quality)),
    ]
    if spec.lock_zoom is not None:
        pairs.append(("lock_zoom", str(spec.lock_zoom)))
    if spec.zoom_offset != 0:
        pairs.append(("zoom_offset", str(spec.zoom_offset)))
    if spec.provider_inc.strip():
        pairs.append(("provider_inc", spec.provider_inc.strip()))
    if spec.provider_exc.strip():
        pairs.append(("provider_exc", spec.provider_exc.strip()))
    if token:
        pairs.append(("token", token))
    return pairs


def build_wmts_capabilities_url(server: ServerInfo, spec: LayerSpec) -> str:
    """Constructs the local OGC WMTS 1.0.0 capabilities URL for `spec`."""
    date_seg = "latest" if spec.source == "google_default" else (spec.date or "latest")
    qs = urlencode(_common_tile_query(spec, server.token))
    return f"{server.url}/wmts/{spec.source}/{date_seg}/WMTSCapabilities.xml?{qs}"


def build_wmts_layer_uri(server: ServerInfo, spec: LayerSpec) -> str:
    """Builds the QGIS `wms` provider URI targeting native 96 DPI 512px WMTS (`gehi_512`)."""
    cap_url = build_wmts_capabilities_url(server, spec)
    encoded_url = quote(cap_url, safe="")
    return (
        "crs=EPSG:3857"
        "&dpiMode=7"
        "&format=image/jpeg"
        "&layers=gehi_512"
        "&styles=default"
        "&tileMatrixSet=GoogleMapsCompatible512"
        f"&url={encoded_url}"
    )


def build_xyz_layer_uri(server: ServerInfo, spec: LayerSpec) -> str:
    """Builds the QGIS `wms` XYZ provider URI for 256px fallback/comparison mode."""
    date_seg = "latest" if spec.source == "google_default" else (spec.date or "latest")
    pairs = [("tile_size", "256")] + _common_tile_query(spec, server.token)
    qs = urlencode(pairs)
    tile_url = f"{server.url}/tiles/{spec.source}/{date_seg}/{{z}}/{{x}}/{{y}}.auto?{qs}"
    encoded_url = quote(tile_url, safe="")
    return f"type=xyz&url={encoded_url}&zmin=0&zmax=21&tilePixelRatio=1"


def build_layer_uri(server: ServerInfo, spec: LayerSpec) -> str:
    if spec.render_mode == "xyz256":
        return build_xyz_layer_uri(server, spec)
    return build_wmts_layer_uri(server, spec)


def should_refresh_dates(
    prev_bbox: tuple[float, float, float, float] | None,
    prev_zoom: int | None,
    new_bbox: tuple[float, float, float, float],
    new_zoom: int,
) -> bool:
    """Returns True when viewport panned >25% or changed zoom level."""
    if prev_bbox is None or prev_zoom is None or prev_zoom != new_zoom:
        return True
    pw = max(1e-6, prev_bbox[2] - prev_bbox[0])
    ph = max(1e-6, prev_bbox[3] - prev_bbox[1])
    pcx = 0.5 * (prev_bbox[0] + prev_bbox[2])
    pcy = 0.5 * (prev_bbox[1] + prev_bbox[3])
    ncx = 0.5 * (new_bbox[0] + new_bbox[2])
    ncy = 0.5 * (new_bbox[1] + new_bbox[3])
    return abs(ncx - pcx) / pw >= _DATES_SHIFT_THRESHOLD or abs(ncy - pcy) / ph >= _DATES_SHIFT_THRESHOLD


def transform_bounds_4326_to_crs(
    bounds_4326: tuple[float, float, float, float],
    dst_crs: Any,
    transform_context: Any,
    pad_ratio: float = 0.10,
) -> Any | None:
    """Transforms a WGS84 `(west, south, east, north)` bbox into `dst_crs` with optional margin."""
    if QgsCoordinateReferenceSystem is None or QgsRectangle is None:
        return None
    west, south, east, north = bounds_4326
    if not all(math.isfinite(v) for v in (west, south, east, north)) or east <= west or north <= south:
        return None

    rect = QgsRectangle(west, south, east, north)
    wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
    try:
        if dst_crs is not None and dst_crs.isValid() and dst_crs != wgs84:
            tx = QgsCoordinateTransform(wgs84, dst_crs, transform_context)
            rect = tx.transformBoundingBox(rect)
    except Exception:
        return None

    if pad_ratio > 0.0:
        dx = rect.width() * pad_ratio
        dy = rect.height() * pad_ratio
        rect = QgsRectangle(
            rect.xMinimum() - dx,
            rect.yMinimum() - dy,
            rect.xMaximum() + dx,
            rect.yMaximum() + dy,
        )
    return rect


def transform_center_4326_to_crs(
    bounds_4326: tuple[float, float, float, float],
    dst_crs: Any,
    transform_context: Any,
) -> Any | None:
    """Transforms the center of a WGS84 bbox into `dst_crs` as a `QgsPointXY`."""
    if QgsCoordinateReferenceSystem is None or QgsPointXY is None:
        return None
    west, south, east, north = bounds_4326
    if not all(math.isfinite(v) for v in (west, south, east, north)):
        return None
    pt = QgsPointXY(0.5 * (west + east), 0.5 * (south + north))
    wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
    try:
        if dst_crs is not None and dst_crs.isValid() and dst_crs != wgs84:
            tx = QgsCoordinateTransform(wgs84, dst_crs, transform_context)
            pt = tx.transform(pt)
    except Exception:
        return None
    return pt


class LayerController(QObject):
    """Manages active & snapshot GEHi layers, double-buffered switching, and viewport sync."""

    layerError = pyqtSignal(str)

    def __init__(
        self,
        iface: Any,
        state: PluginState,
        api: GehiApiClient,
        parent: QObject | None = None,
    ) -> None:
        super().__init__(parent)
        self._iface = iface
        self._state = state
        self._api = api

        self._active_layer_id: str | None = None
        self._staging_layer_id: str | None = None
        self._staging_spec: LayerSpec | None = None
        self._staging_old_id: str | None = None
        self._commit_scheduled: bool = False

        self._last_dates_bbox: tuple[float, float, float, float] | None = None
        self._last_dates_zoom: int | None = None
        self._last_dates_source: str | None = None

        self._viewport_timer = QTimer(self)
        self._viewport_timer.setSingleShot(True)
        self._viewport_timer.setInterval(_VIEWPORT_DEBOUNCE_MS)
        self._viewport_timer.timeout.connect(self._on_viewport_debounced)

        self._staging_timer = QTimer(self)
        self._staging_timer.setSingleShot(True)
        self._staging_timer.setInterval(_STAGING_TIMEOUT_MS)
        self._staging_timer.timeout.connect(self._commit_staging_layer)

        self._canvas = iface.mapCanvas() if iface is not None else None
        if self._canvas is not None:
            self._canvas.extentsChanged.connect(self._on_canvas_extents_changed)
            self._canvas.renderComplete.connect(self._on_canvas_render_complete)

        if QgsProject is not None:
            QgsProject.instance().layerWillBeRemoved.connect(self._on_layer_will_be_removed)

    def cleanup(self) -> None:
        self._viewport_timer.stop()
        self._staging_timer.stop()
        self._cancel_staging_layer()
        if self._canvas is not None:
            try:
                self._canvas.extentsChanged.disconnect(self._on_canvas_extents_changed)
                self._canvas.renderComplete.disconnect(self._on_canvas_render_complete)
            except Exception:
                pass
        if QgsProject is not None:
            try:
                QgsProject.instance().layerWillBeRemoved.disconnect(self._on_layer_will_be_removed)
            except Exception:
                pass

    def active_layer(self) -> Any | None:
        if QgsProject is None or not self._active_layer_id:
            return None
        return QgsProject.instance().mapLayer(self._active_layer_id)

    def has_gehi_layers_in_project(self) -> bool:
        return bool(self._iter_project_gehi_layers())

    def _iter_project_gehi_layers(self) -> list[tuple[Any, LayerSpec, str]]:
        if QgsProject is None:
            return []
        found: list[tuple[Any, LayerSpec, str]] = []
        for layer in QgsProject.instance().mapLayers().values():
            raw = layer.customProperty(SPEC_PROPERTY_KEY)
            if not raw:
                continue
            spec = LayerSpec.from_json(str(raw))
            if spec is not None:
                role = str(layer.customProperty(ROLE_PROPERTY_KEY) or ROLE_ACTIVE)
                found.append((layer, spec, role))
        return found

    def get_canvas_viewport_wgs84(self) -> tuple[tuple[float, float, float, float], float, float, int] | None:
        """Returns `((west, south, east, north), center_lon, center_lat, ground_zoom)` for the canvas."""
        if self._canvas is None or QgsCoordinateReferenceSystem is None:
            return None
        extent = self._canvas.extent()
        if extent.isEmpty() or not math.isfinite(extent.width()) or extent.width() <= 0.0:
            return None

        src_crs = self._canvas.mapSettings().destinationCrs()
        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        merc = QgsCoordinateReferenceSystem("EPSG:3857")
        ctx = QgsProject.instance().transformContext()

        try:
            if src_crs.isValid() and src_crs != wgs84:
                tx_4326 = QgsCoordinateTransform(src_crs, wgs84, ctx)
                ext_4326 = tx_4326.transformBoundingBox(extent)
            else:
                ext_4326 = extent
        except Exception:
            return None

        west = max(-180.0, min(180.0, ext_4326.xMinimum()))
        east = max(-180.0, min(180.0, ext_4326.xMaximum()))
        south = max(-85.051128, min(85.051128, ext_4326.yMinimum()))
        north = max(-85.051128, min(85.051128, ext_4326.yMaximum()))
        if east <= west or north <= south:
            return None

        # Compute accurate EPSG:3857 meters-per-pixel for zoom calculation
        mpp_3857 = self._canvas.mapUnitsPerPixel()
        try:
            if src_crs.isValid() and src_crs != merc:
                tx_3857 = QgsCoordinateTransform(src_crs, merc, ctx)
                ext_3857 = tx_3857.transformBoundingBox(extent)
                w_px = max(1, self._canvas.width())
                mpp_3857 = ext_3857.width() / float(w_px)
        except Exception:
            pass

        zoom = resolution_to_xyz_zoom(mpp_3857)
        cx = 0.5 * (west + east)
        cy = 0.5 * (south + north)
        return (west, south, east, north), cx, cy, zoom

    def ensure_active_layer(self) -> None:
        """Creates or updates the active GEHi layer to match current `PluginState`."""
        server = self._state.server_info
        if server is None or QgsRasterLayer is None or QgsProject is None:
            return

        spec = self._state.current_layer_spec(is_snapshot=False)
        existing = self.active_layer()

        # Recover an existing active layer from the project if pointer was cleared
        if existing is None:
            for layer, _sp, role in self._iter_project_gehi_layers():
                if role == ROLE_ACTIVE:
                    self._active_layer_id = layer.id()
                    existing = layer
                    break

        if existing is None:
            layer = self._create_raster_layer(server, spec, ROLE_ACTIVE)
            if layer is None:
                return
            QgsProject.instance().addMapLayer(layer, True)
            self._active_layer_id = layer.id()
            self._schedule_viewport_sync(force_dates=True)
            return

        # Skip redundant swap if active layer already carries the exact same spec and server port
        cur_raw = existing.customProperty(SPEC_PROPERTY_KEY)
        if cur_raw == spec.to_json() and server.url in existing.source():
            return

        self._switch_active_layer_double_buffered(server, existing, spec)

    def _switch_active_layer_double_buffered(
        self, server: ServerInfo, old_layer: Any, new_spec: LayerSpec
    ) -> None:
        """Zero-white-flash switch: keeps old layer visible underneath while staging new layer on top,
        then removes old layer atomically on `renderComplete` (or 1.5s fallback).
        """
        self._cancel_staging_layer()

        # Immediately warm the new date over the visible canvas before QGIS pulls tiles
        vp = self.get_canvas_viewport_wgs84()
        if vp is not None:
            bbox, cx, cy, zoom = vp
            gen = self._state.next_viewport_gen()
            self._api.post_viewport(cx, cy, zoom, gen)
            self._api.post_prefetch(
                bbox,
                zoom,
                new_spec.source,
                [new_spec.date],
                tile_size=512 if new_spec.render_mode == "wmts512" else 256,
                policy=new_spec.policy,
                fallback=new_spec.fallback,
                lock_zoom=new_spec.lock_zoom,
                generation=gen,
            )

        staging = self._create_raster_layer(server, new_spec, ROLE_ACTIVE)
        if staging is None:
            return

        project = QgsProject.instance()
        root = project.layerTreeRoot()
        old_node = root.findLayer(old_layer.id())

        project.addMapLayer(staging, False)
        if old_node is not None and old_node.parent() is not None:
            parent_group = old_node.parent()
            idx = parent_group.children().index(old_node)
            parent_group.insertLayer(idx, staging)
        else:
            root.insertLayer(0, staging)

        self._staging_layer_id = staging.id()
        self._staging_spec = new_spec
        self._staging_old_id = old_layer.id()
        self._staging_timer.start()

        if self._canvas is not None:
            self._canvas.refresh()

    def _on_canvas_render_complete(self, _painter: Any = None) -> None:
        # Defer removeMapLayer out of QgsMapCanvas.renderComplete's C++ callback stack
        # to avoid re-entrant QgsMapLayer destruction crashes while tiles are still cancelling.
        if self._staging_layer_id is not None and not self._commit_scheduled:
            self._commit_scheduled = True
            QTimer.singleShot(0, self._commit_staging_layer)

    def _commit_staging_layer(self) -> None:
        self._commit_scheduled = False
        self._staging_timer.stop()
        staging_id = self._staging_layer_id
        old_id = self._staging_old_id
        self._staging_layer_id = None
        self._staging_spec = None
        self._staging_old_id = None

        if staging_id is None or QgsProject is None:
            return

        project = QgsProject.instance()
        if project.mapLayer(staging_id) is not None:
            self._active_layer_id = staging_id
        if old_id and old_id != staging_id and project.mapLayer(old_id) is not None:
            try:
                project.removeMapLayer(old_id)
            except Exception:
                pass

    def _cancel_staging_layer(self) -> None:
        self._commit_scheduled = False
        self._staging_timer.stop()
        staging_id = self._staging_layer_id
        self._staging_layer_id = None
        self._staging_spec = None
        self._staging_old_id = None

        if staging_id and QgsProject is not None:
            project = QgsProject.instance()
            if project.mapLayer(staging_id) is not None:
                try:
                    project.removeMapLayer(staging_id)
                except Exception:
                    pass

    def _create_raster_layer(self, server: ServerInfo, spec: LayerSpec, role: str) -> Any | None:
        if QgsRasterLayer is None:
            return None
        uri = build_layer_uri(server, spec)
        name = format_layer_name(spec)
        layer = QgsRasterLayer(uri, name, "wms")
        if not layer.isValid():
            # Graceful fallback to XYZ 256px if WMTS capabilities failed transiently
            if spec.render_mode == "wmts512":
                fallback_spec = LayerSpec(
                    source=spec.source,
                    date=spec.date,
                    render_mode="xyz256",
                    policy=spec.policy,
                    fallback=spec.fallback,
                    lock_zoom=spec.lock_zoom,
                    zoom_offset=spec.zoom_offset,
                    default_fallback=spec.default_fallback,
                    quality=spec.quality,
                    is_snapshot=spec.is_snapshot,
                    display_date=spec.display_date,
                )
                layer = QgsRasterLayer(build_xyz_layer_uri(server, fallback_spec), name, "wms")
            if not layer.isValid():
                self.layerError.emit(f"Failed to load GEHi layer: {layer.error().message()}")
                return None

        layer.setCustomProperty(SPEC_PROPERTY_KEY, spec.to_json())
        layer.setCustomProperty(ROLE_PROPERTY_KEY, role)
        return layer

    def create_snapshot_layer(self) -> bool:
        """Pins the current source + date as an independent persistent snapshot layer."""
        server = self._state.server_info
        if server is None or QgsProject is None:
            return False
        spec = self._state.current_layer_spec(is_snapshot=True)
        layer = self._create_raster_layer(server, spec, ROLE_SNAPSHOT)
        if layer is None:
            return False
        QgsProject.instance().addMapLayer(layer, True)
        return True

    def reconnect_project_layers(self, server: ServerInfo) -> bool:
        """Silently rewrites all GEHi layers (active + snapshots) to the new server URL & token.

        Returns True if at least one GEHi layer was found and reconnected.
        """
        layers = self._iter_project_gehi_layers()
        if not layers:
            return False

        restored_active = False
        for layer, spec, role in layers:
            new_uri = build_layer_uri(server, spec)
            layer.setDataSource(new_uri, layer.name(), "wms")
            layer.setCustomProperty(SPEC_PROPERTY_KEY, spec.to_json())
            layer.triggerRepaint()

            if role == ROLE_ACTIVE and not restored_active:
                self._active_layer_id = layer.id()
                restored_active = True
                # Restore plugin UI state from persisted active layer spec
                self._state.set_source(spec.source)
                self._state.set_date(spec.date, spec.display_date)
                self._state.set_render_mode(spec.render_mode)
                if spec.lock_zoom is not None:
                    self._state.set_locked_zoom(spec.lock_zoom)

        if self._canvas is not None:
            self._canvas.refresh()
        self._schedule_viewport_sync(force_dates=True)
        return True

    def remove_active_layers(self) -> None:
        """Removes the active GEHi layer (and any pending staging layer), keeping user snapshots."""
        self._cancel_staging_layer()
        if QgsProject is None:
            return
        project = QgsProject.instance()
        if self._active_layer_id and project.mapLayer(self._active_layer_id) is not None:
            project.removeMapLayer(self._active_layer_id)
        self._active_layer_id = None
        for layer, _spec, role in self._iter_project_gehi_layers():
            if role == ROLE_ACTIVE:
                project.removeMapLayer(layer.id())

    def refresh_layer_titles(self) -> None:
        """Updates active/snapshot layer display names after UI language change."""
        for layer, spec, _role in self._iter_project_gehi_layers():
            layer.setName(format_layer_name(spec))

    def trigger_dates_refresh(self) -> None:
        self._last_dates_source = None
        self._schedule_viewport_sync(force_dates=True)

    def zoom_to_tile_bounds(
        self,
        bounds_4326: tuple[float, float, float, float],
        pad_ratio: float = 0.10,
    ) -> bool:
        """Zooms the map canvas to `bounds_4326` (transformed to canvas CRS with ~10% margin)."""
        if self._canvas is None or QgsProject is None:
            return False
        dst_crs = self._canvas.mapSettings().destinationCrs()
        ctx = QgsProject.instance().transformContext()
        rect = transform_bounds_4326_to_crs(bounds_4326, dst_crs, ctx, pad_ratio=pad_ratio)
        if rect is None or rect.isEmpty():
            return False
        self._canvas.setExtent(rect)
        self._canvas.refresh()
        return True

    def pan_to_tile_bounds(self, bounds_4326: tuple[float, float, float, float]) -> bool:
        """Pans the map canvas center to the tile center while preserving current map scale."""
        if self._canvas is None or QgsProject is None:
            return False
        dst_crs = self._canvas.mapSettings().destinationCrs()
        ctx = QgsProject.instance().transformContext()
        center = transform_center_4326_to_crs(bounds_4326, dst_crs, ctx)
        if center is None:
            return False
        self._canvas.setCenter(center)
        self._canvas.refresh()
        return True

    def switch_date_and_lock_zoom(
        self,
        date_selector: str,
        display_date: str,
        target_zoom: int,
        tile_bounds: tuple[float, float, float, float] | None = None,
        *,
        item_source: str = "",
    ) -> None:
        """Switches date and locks to `target_zoom`; zooms to tile first if delta > ZOOM_LOCK_MAX_DELTA."""
        if (
            tile_bounds is not None
            and target_zoom - self._state.canvas_zoom > ZOOM_LOCK_MAX_DELTA
        ):
            self.zoom_to_tile_bounds(tile_bounds, pad_ratio=0.10)
            self._state.set_canvas_zoom(target_zoom)
        self._state.set_locked_zoom(target_zoom)
        if date_selector:
            self._state.set_date(date_selector, display_date, item_source=item_source)
        self.ensure_active_layer()

    def create_comparison_layer(self, spec: LayerSpec) -> Any | None:
        """Creates a standalone `QgsRasterLayer` for A/B Swipe rendering (not added to layer tree)."""
        server = self._state.server_info
        if server is None or QgsRasterLayer is None:
            return None
        uri = build_layer_uri(server, spec)
        layer = QgsRasterLayer(uri, format_layer_name(spec), "wms")
        if not layer.isValid():
            return None
        return layer

    def load_exported_output(self, out_path: str) -> Any | None:
        """Loads an exported GeoTIFF, GeoPackage, or MBTiles raster into the active QGIS project."""
        if not out_path or QgsRasterLayer is None or QgsProject is None:
            return None
        from pathlib import Path

        path_obj = Path(out_path)
        if not path_obj.is_file():
            return None
        layer = QgsRasterLayer(str(path_obj), path_obj.stem, "gdal")
        if not layer.isValid():
            return None
        QgsProject.instance().addMapLayer(layer, True)
        return layer

    def _on_layer_will_be_removed(self, layer_id: str) -> None:
        if layer_id == self._active_layer_id:
            self._active_layer_id = None
        if layer_id == self._staging_layer_id:
            self._staging_layer_id = None
            self._staging_timer.stop()

    def _on_canvas_extents_changed(self) -> None:
        if self._state.server_info is None:
            return
        if self.active_layer() is None and not self._state.hud_visible:
            return
        self._viewport_timer.start()

    def _schedule_viewport_sync(self, *, force_dates: bool = False) -> None:
        if force_dates:
            self._last_dates_bbox = None
            self._last_dates_zoom = None
        self._viewport_timer.start()

    def _on_viewport_debounced(self) -> None:
        if self._state.server_info is None:
            return
        vp = self.get_canvas_viewport_wgs84()
        if vp is None:
            return
        bbox, cx, cy, zoom = vp
        self._state.set_canvas_center_lat(cy)

        # Evaluate anti-explosion zoom lock guardrail on zoom change
        lock_state_flipped = self._state.set_canvas_zoom(zoom)
        if lock_state_flipped and self.active_layer() is not None:
            self.ensure_active_layer()

        gen = self._state.next_viewport_gen()
        self._api.post_viewport(cx, cy, zoom, gen)

        if self.active_layer() is not None:
            spec = self._state.current_layer_spec(is_snapshot=False)
            self._api.post_prefetch(
                bbox,
                zoom,
                spec.source,
                [spec.date],
                tile_size=512 if spec.render_mode == "wmts512" else 256,
                policy=spec.policy,
                fallback=spec.fallback,
                lock_zoom=spec.lock_zoom,
                generation=gen,
            )

        if self._state.source == "google_default":
            self._state.set_dates_loading(False)
            return

        need_dates = (
            self._last_dates_source != self._state.source
            or should_refresh_dates(self._last_dates_bbox, self._last_dates_zoom, bbox, zoom)
        )
        if need_dates:
            self._last_dates_bbox = bbox
            self._last_dates_zoom = zoom
            self._last_dates_source = self._state.source
            self._state.set_dates_loading(True)
            self._api.fetch_dates(bbox, zoom, self._state.source, fallback=0)
