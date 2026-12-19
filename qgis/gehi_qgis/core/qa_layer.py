"""QA Grid payload classification, summary statistics, and QGIS memory polygon layer builder."""

from __future__ import annotations

import math
from typing import Any

from qgis.PyQt import QtCore
from qgis.PyQt.QtGui import QColor

from ..i18n import tr

try:
    from qgis.core import (
        QgsCategorizedSymbolRenderer,
        QgsFeature,
        QgsField,
        QgsFillSymbol,
        QgsGeometry,
        QgsPointXY,
        QgsProject,
        QgsRendererCategory,
        QgsVectorLayer,
    )
except Exception:  # pragma: no cover - fallback stub for headless non-QGIS checks
    QgsCategorizedSymbolRenderer = None  # type: ignore[assignment]
    QgsFeature = None  # type: ignore[assignment]
    QgsField = None  # type: ignore[assignment]
    QgsFillSymbol = None  # type: ignore[assignment]
    QgsGeometry = None  # type: ignore[assignment]
    QgsPointXY = None  # type: ignore[assignment]
    QgsProject = None  # type: ignore[assignment]
    QgsRendererCategory = None  # type: ignore[assignment]
    QgsVectorLayer = None  # type: ignore[assignment]

QA_ROLE_KEY = "gehi/role"
QA_ROLE_VALUE = "qa_grid"

QA_STATUS_VALUES: tuple[str, ...] = (
    "exact",
    "date_shifted",
    "zoom_fallback",
    "default_layer",
    "missing",
)

# Subtle translucent fills (alpha ~24) and crisp 0.45mm borders per QA status
QA_STATUS_STYLES: dict[str, tuple[str, int]] = {
    "exact": ("#4a9d5b", 24),
    "date_shifted": ("#d49a2a", 24),
    "zoom_fallback": ("#d97236", 24),
    "default_layer": ("#5c85b8", 24),
    "missing": ("#c94a4a", 24),
}


def qa_status_label(status: str) -> str:
    """Returns a localized display label for a QA tile status."""
    if status == "exact":
        return tr("Exact")
    if status == "date_shifted":
        return tr("Date shifted")
    if status == "zoom_fallback":
        return tr("Zoom fallback")
    if status == "default_layer":
        return tr("Base layer")
    return tr("Missing")


def _safe_int(value: Any) -> int | None:
    if value is None or isinstance(value, bool):
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def extract_qa_grid(payload: dict[str, Any] | None) -> dict[str, Any]:
    """Safely extracts the inner `qa_grid` dictionary from either a wrapper or direct payload."""
    if not isinstance(payload, dict):
        return {}
    inner = payload.get("qa_grid")
    if isinstance(inner, dict):
        return inner
    return payload


def classify_qa_properties(props: dict[str, Any] | None) -> str:
    """Classifies a single QA grid tile feature into one of `QA_STATUS_VALUES`."""
    if not isinstance(props, dict):
        return "missing"
    if not props.get("found"):
        return "missing"
    if props.get("is_default_layer"):
        return "default_layer"
    depth = _safe_int(props.get("fallback_depth")) or 0
    if props.get("is_fallback") or depth > 0:
        return "zoom_fallback"
    date_diff = props.get("date_diff_days")
    if date_diff not in (None, 0):
        return "date_shifted"
    return "exact"


def summarize_qa_payload(payload: dict[str, Any] | None) -> dict[str, Any]:
    """Extracts summary counts by QA status and unique dates from a `/api/qa-grid` payload."""
    qa_grid = extract_qa_grid(payload)
    geojson = qa_grid.get("geojson") if isinstance(qa_grid.get("geojson"), dict) else {}
    raw_features = geojson.get("features") if isinstance(geojson.get("features"), list) else []

    counts: dict[str, int] = {status: 0 for status in QA_STATUS_VALUES}
    discovered_dates: set[str] = set()

    for feat in raw_features:
        if not isinstance(feat, dict):
            continue
        props = feat.get("properties") if isinstance(feat.get("properties"), dict) else {}
        status = classify_qa_properties(props)
        counts[status] += 1
        actual_date = str(props.get("actual_date") or "").strip()
        if actual_date:
            discovered_dates.add(actual_date)

    raw_unique_dates = qa_grid.get("unique_dates")
    if isinstance(raw_unique_dates, list):
        unique_dates = [str(d).strip() for d in raw_unique_dates if str(d).strip()]
    else:
        unique_dates = sorted(discovered_dates)

    total_tiles = _safe_int(qa_grid.get("total_tiles"))
    if total_tiles is None:
        total_tiles = len(raw_features)

    missing_tiles = _safe_int(qa_grid.get("missing_tiles"))
    if missing_tiles is None:
        missing_tiles = counts["missing"]

    resolved_tiles = _safe_int(qa_grid.get("resolved_tiles"))
    if resolved_tiles is None:
        resolved_tiles = max(0, total_tiles - missing_tiles)

    fallback_tiles = _safe_int(qa_grid.get("fallback_tiles"))
    if fallback_tiles is None:
        fallback_tiles = counts["zoom_fallback"]

    default_layer_tiles = _safe_int(qa_grid.get("default_layer_tiles"))
    if default_layer_tiles is None:
        default_layer_tiles = counts["default_layer"]

    return {
        "source": str(qa_grid.get("source") or ""),
        "requested_zoom": _safe_int(qa_grid.get("requested_zoom")),
        "effective_zoom": _safe_int(qa_grid.get("effective_zoom")),
        "target_date": str(qa_grid.get("target_date") or ""),
        "match_policy": str(qa_grid.get("match_policy") or ""),
        "total_tiles": total_tiles,
        "resolved_tiles": resolved_tiles,
        "fallback_tiles": fallback_tiles,
        "default_layer_tiles": default_layer_tiles,
        "missing_tiles": missing_tiles,
        "counts": counts,
        "unique_dates": unique_dates,
    }


def _make_qgs_field(name: str, kind: str) -> Any:
    """Creates a `QgsField` using Qt6 `QMetaType.Type` with clean Qt5 `QVariant` fallback."""
    meta_type = getattr(QtCore, "QMetaType", None)
    if meta_type is not None:
        meta_enum = getattr(meta_type, "Type", None)
        member = "QString" if kind == "string" else "Int"
        if meta_enum is not None and hasattr(meta_enum, member):
            try:
                return QgsField(name, getattr(meta_enum, member))
            except TypeError:
                pass
    variant = getattr(QtCore, "QVariant", None)
    if variant is not None:
        member = "String" if kind == "string" else "Int"
        if hasattr(variant, member):
            return QgsField(name, getattr(variant, member))
    return QgsField(name)


def _extract_provider_label(props: dict[str, Any]) -> str:
    for key in ("copyright", "item_title"):
        val = str(props.get(key) or "").strip()
        if val:
            return val
    provider_id = _safe_int(props.get("provider_id"))
    if provider_id is not None:
        return str(provider_id)
    return ""


def _build_polygon_geometry(geom_dict: Any) -> Any | None:
    if not isinstance(geom_dict, dict) or geom_dict.get("type") != "Polygon":
        return None
    coords = geom_dict.get("coordinates")
    if not isinstance(coords, list) or not coords or not isinstance(coords[0], list):
        return None

    ring: list[Any] = []
    for pt in coords[0]:
        if not isinstance(pt, (list, tuple)) or len(pt) < 2:
            continue
        try:
            x = float(pt[0])
            y = float(pt[1])
        except (TypeError, ValueError):
            continue
        if math.isfinite(x) and math.isfinite(y):
            ring.append(QgsPointXY(x, y))

    if len(ring) < 3:
        return None
    if ring[0] != ring[-1]:
        ring.append(QgsPointXY(ring[0].x(), ring[0].y()))
    return QgsGeometry.fromPolygonXY([ring])


def _default_qa_layer_name(qa_grid: dict[str, Any]) -> str:
    target_date = str(qa_grid.get("target_date") or "").strip()
    eff_zoom = _safe_int(qa_grid.get("effective_zoom"))
    if eff_zoom is None:
        eff_zoom = _safe_int(qa_grid.get("requested_zoom"))

    if target_date and eff_zoom is not None:
        return tr("GEHi QA Grid [{date} Z{zoom}]", date=target_date, zoom=eff_zoom)
    if target_date:
        return tr("GEHi QA Grid [{date}]", date=target_date)
    return tr("GEHi QA Grid")


def build_qa_memory_layer(
    payload: dict[str, Any],
    layer_name: str | None = None,
) -> QgsVectorLayer | None:
    """Converts a `/api/qa-grid` JSON payload into a styled EPSG:4326 QGIS memory polygon layer."""
    if (
        QgsVectorLayer is None
        or QgsFeature is None
        or QgsField is None
        or QgsGeometry is None
        or QgsPointXY is None
    ):
        return None

    qa_grid = extract_qa_grid(payload)
    name = (layer_name or "").strip() or _default_qa_layer_name(qa_grid)

    layer = QgsVectorLayer("Polygon?crs=EPSG:4326", name, "memory")
    if not layer.isValid():
        return None

    provider = layer.dataProvider()
    if provider is None:
        return None

    fields = [
        _make_qgs_field("tile_id", "string"),
        _make_qgs_field("status", "string"),
        _make_qgs_field("actual_date", "string"),
        _make_qgs_field("date_diff_days", "int"),
        _make_qgs_field("got_level", "int"),
        _make_qgs_field("fallback_depth", "int"),
        _make_qgs_field("provider", "string"),
        _make_qgs_field("is_default", "int"),
        _make_qgs_field("release_num", "int"),
    ]
    provider.addAttributes(fields)
    layer.updateFields()

    geojson = qa_grid.get("geojson") if isinstance(qa_grid.get("geojson"), dict) else {}
    raw_features = geojson.get("features") if isinstance(geojson.get("features"), list) else []

    qgs_features: list[Any] = []
    layer_fields = layer.fields()

    for item in raw_features:
        if not isinstance(item, dict):
            continue
        geom = _build_polygon_geometry(item.get("geometry"))
        if geom is None or geom.isEmpty():
            continue
        props = item.get("properties") if isinstance(item.get("properties"), dict) else {}
        status = classify_qa_properties(props)

        feat = QgsFeature(layer_fields)
        feat.setGeometry(geom)
        feat.setAttributes(
            [
                str(props.get("tile_path") or props.get("got_tile_path") or ""),
                status,
                str(props.get("actual_date") or ""),
                _safe_int(props.get("date_diff_days")),
                _safe_int(props.get("got_level")),
                _safe_int(props.get("fallback_depth")) or 0,
                _extract_provider_label(props),
                1 if props.get("is_default_layer") else 0,
                _safe_int(props.get("release_num")),
            ]
        )
        qgs_features.append(feat)

    if qgs_features:
        provider.addFeatures(qgs_features)
        layer.updateExtents()

    if (
        QgsCategorizedSymbolRenderer is not None
        and QgsRendererCategory is not None
        and QgsFillSymbol is not None
    ):
        categories: list[Any] = []
        for status in QA_STATUS_VALUES:
            stroke_hex, fill_alpha = QA_STATUS_STYLES[status]
            stroke_color = QColor(stroke_hex)
            fill_color = QColor(stroke_color)
            fill_color.setAlpha(fill_alpha)
            symbol = QgsFillSymbol.createSimple(
                {
                    "color": (
                        f"{fill_color.red()},{fill_color.green()},"
                        f"{fill_color.blue()},{fill_color.alpha()}"
                    ),
                    "outline_color": (
                        f"{stroke_color.red()},{stroke_color.green()},"
                        f"{stroke_color.blue()},235"
                    ),
                    "outline_width": "0.45",
                    "outline_width_unit": "MM",
                    "outline_style": "solid",
                    "style": "solid",
                }
            )
            categories.append(QgsRendererCategory(status, symbol, qa_status_label(status)))
        layer.setRenderer(QgsCategorizedSymbolRenderer("status", categories))

    layer.setCustomProperty(QA_ROLE_KEY, QA_ROLE_VALUE)
    return layer


def find_qa_layers(project: Any | None = None) -> list[Any]:
    """Returns all GEHi QA grid layers currently in `project` (defaults to `QgsProject.instance()`)."""
    proj = project
    if proj is None:
        if QgsProject is None:
            return []
        proj = QgsProject.instance()
    if proj is None:
        return []
    return [
        layer
        for layer in proj.mapLayers().values()
        if str(layer.customProperty(QA_ROLE_KEY) or "") == QA_ROLE_VALUE
    ]


def remove_qa_layers(project: Any | None = None) -> int:
    """Removes all GEHi QA grid layers from `project` and returns the count removed."""
    proj = project
    if proj is None:
        if QgsProject is None:
            return 0
        proj = QgsProject.instance()
    if proj is None:
        return 0
    layers = find_qa_layers(proj)
    for layer in layers:
        proj.removeMapLayer(layer.id())
    return len(layers)
