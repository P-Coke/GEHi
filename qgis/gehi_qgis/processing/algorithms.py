"""QGIS Processing algorithms powered by the local `gehi serve` REST API."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
from typing import Any

from qgis.core import (
    Qgis,
    QgsCoordinateReferenceSystem,
    QgsFeature,
    QgsFeatureSink,
    QgsField,
    QgsFields,
    QgsGeometry,
    QgsPointXY,
    QgsProcessing,
    QgsProcessingAlgorithm,
    QgsProcessingException,
    QgsProcessingOutputNumber,
    QgsProcessingParameterBoolean,
    QgsProcessingParameterEnum,
    QgsProcessingParameterExtent,
    QgsProcessingParameterFeatureSink,
    QgsProcessingParameterFeatureSource,
    QgsProcessingParameterField,
    QgsProcessingParameterFileDestination,
    QgsProcessingParameterFolderDestination,
    QgsProcessingParameterNumber,
    QgsProcessingParameterString,
    QgsWkbTypes,
)
from qgis.PyQt import QtCore, QtGui

from ..compat import IS_QT6, load_icon
from ..core.state import ServerInfo
from ..i18n import tr
from .http_client import (
    ServerHttpError,
    SyncGehiHttpClient,
    build_batch_tasks_for_features,
    extent_to_wgs84_bbox,
    source_to_inline_features,
    write_catalog_csv,
    write_coverage_matrix_csv,
)


def _scoped(owner: Any, scope_name: str, member: str) -> Any:
    scope = getattr(owner, scope_name, None)
    if scope is not None and hasattr(scope, member):
        return getattr(scope, member)
    return getattr(owner, member)


_TYPE_VECTOR_POLYGON = _scoped(QgsProcessing, "SourceType", "TypeVectorPolygon")
_NUM_INTEGER = _scoped(QgsProcessingParameterNumber, "Type", "Integer")
_NUM_DOUBLE = _scoped(QgsProcessingParameterNumber, "Type", "Double")
_FIELD_ANY = _scoped(QgsProcessingParameterField, "DataType", "Any")
_SINK_FAST_INSERT = _scoped(QgsFeatureSink, "Flag", "FastInsert")
_WKB_POLYGON = (
    Qgis.WkbType.Polygon
    if hasattr(Qgis, "WkbType") and hasattr(Qgis.WkbType, "Polygon")
    else _scoped(QgsWkbTypes, "Type", "Polygon")
)

_SINGLE_SOURCES: tuple[str, ...] = ("google", "wayback")
_CATALOG_SOURCES: tuple[str, ...] = ("all", "google", "wayback")
_MATCH_POLICIES: tuple[str, ...] = ("on_or_before", "exact", "closest", "on_or_after")
_PACK_FORMATS: tuple[str, ...] = ("tif", "gpkg", "mbtiles")
_COMPRESSIONS: tuple[str, ...] = ("jpeg_passthrough", "deflate", "zstd", "lzw", "jpeg")


def _make_field(name: str, kind: str) -> QgsField:
    """Creates a `QgsField` compatible across Qt5 (QGIS 3.40) and Qt6 (QGIS 4.0+)."""
    meta_type_enum = getattr(getattr(QtCore, "QMetaType", None), "Type", None)
    if IS_QT6 or meta_type_enum is not None:
        meta_map = {
            "string": meta_type_enum.QString,
            "int": meta_type_enum.Int,
            "bool": meta_type_enum.Bool,
            "double": meta_type_enum.Double,
        }
        try:
            return QgsField(name, meta_map[kind])
        except TypeError:
            pass

    qvariant = getattr(QtCore, "QVariant", None)
    variant_map = {
        "string": qvariant.String,
        "int": qvariant.Int,
        "bool": qvariant.Bool,
        "double": qvariant.Double,
    }
    return QgsField(name, variant_map[kind])


def _resolve_enum_value(
    options: tuple[str, ...],
    raw_index: int,
    default_index: int = 0,
) -> str:
    if 0 <= raw_index < len(options):
        return options[raw_index]
    return options[default_index]


def _classify_qa_status(props: dict[str, Any]) -> str:
    if not bool(props.get("found", False)):
        return "missing"
    if bool(props.get("is_default_layer", False)):
        return "default_layer"
    fallback_depth = props.get("fallback_depth") or 0
    if bool(props.get("is_fallback", False)) or int(fallback_depth) > 0:
        return "zoom_fallback"
    diff = props.get("date_diff_days")
    if diff is not None:
        try:
            if int(diff) != 0:
                return "date_fallback"
        except (TypeError, ValueError):
            pass
    return "exact"


def _geojson_polygon_to_qgs_geometry(geom_dict: dict[str, Any]) -> QgsGeometry:
    geom_type = str(geom_dict.get("type") or "")
    coords = geom_dict.get("coordinates")
    if not isinstance(coords, list):
        return QgsGeometry()

    if geom_type == "Polygon":
        rings: list[list[QgsPointXY]] = []
        for ring in coords:
            if isinstance(ring, list):
                pts = [
                    QgsPointXY(float(pt[0]), float(pt[1]))
                    for pt in ring
                    if isinstance(pt, (list, tuple)) and len(pt) >= 2
                ]
                if len(pts) >= 3:
                    rings.append(pts)
        if rings:
            return QgsGeometry.fromPolygonXY(rings)
        return QgsGeometry()

    if geom_type == "MultiPolygon":
        polygons: list[list[list[QgsPointXY]]] = []
        for poly in coords:
            if not isinstance(poly, list):
                continue
            rings = []
            for ring in poly:
                if isinstance(ring, list):
                    pts = [
                        QgsPointXY(float(pt[0]), float(pt[1]))
                        for pt in ring
                        if isinstance(pt, (list, tuple)) and len(pt) >= 2
                    ]
                    if len(pts) >= 3:
                        rings.append(pts)
            if rings:
                polygons.append(rings)
        if polygons:
            return QgsGeometry.fromMultiPolygonXY(polygons)

    return QgsGeometry()


def _parse_int_or_none(value: Any) -> int | None:
    if value is None or isinstance(value, bool):
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


class _BaseGehiAlgorithm(QgsProcessingAlgorithm):
    """Shared server lookup and lifecycle helpers for all GEHi Processing algorithms."""

    def __init__(self, server_getter: Callable[[], ServerInfo | None]) -> None:
        super().__init__()
        self._server_getter = server_getter

    def group(self) -> str:
        return ""

    def groupId(self) -> str:  # noqa: N802
        return ""

    def icon(self) -> QtGui.QIcon:
        return load_icon("gehi_main.svg")

    def createInstance(self) -> QgsProcessingAlgorithm:  # noqa: N802
        return type(self)(self._server_getter)

    def _require_server(self) -> ServerInfo:
        info = self._server_getter() if self._server_getter is not None else None
        if info is None:
            raise QgsProcessingException(
                tr(
                    "GEHi local server is not running. "
                    "Open the GEHi timeline HUD first to start the service."
                )
            )
        return info

    def _make_client(self, timeout: float = 60.0) -> SyncGehiHttpClient:
        return SyncGehiHttpClient(self._require_server(), timeout=timeout)

    def _extent_to_bbox(
        self,
        parameters: dict[str, Any],
        param_name: str,
        context: Any,
    ) -> tuple[float, float, float, float]:
        extent = self.parameterAsExtent(parameters, param_name, context)
        src_crs = self.parameterAsExtentCrs(parameters, param_name, context)
        if (src_crs is None or not src_crs.isValid()) and context is not None:
            project = context.project() if hasattr(context, "project") else None
            if project is not None and project.crs().isValid():
                src_crs = project.crs()
            else:
                src_crs = QgsCoordinateReferenceSystem("EPSG:4326")
        try:
            return extent_to_wgs84_bbox(extent, src_crs, context.transformContext())
        except ValueError as exc:
            raise QgsProcessingException(str(exc)) from exc


class GehiDownloadAlgorithm(_BaseGehiAlgorithm):
    """Downloads historical satellite imagery for an extent via `/api/jobs/download`."""

    EXTENT = "EXTENT"
    SOURCE = "SOURCE"
    DATE = "DATE"
    ZOOM = "ZOOM"
    MATCH_POLICY = "MATCH_POLICY"
    FALLBACK_LEVELS = "FALLBACK_LEVELS"
    PACK = "PACK"
    COMPRESSION = "COMPRESSION"
    OVERVIEWS = "OVERVIEWS"
    COG = "COG"
    STAC = "STAC"
    OVERWRITE = "OVERWRITE"
    OUTPUT = "OUTPUT"

    def name(self) -> str:
        return "download"

    def displayName(self) -> str:  # noqa: N802
        return tr("Download Historical Imagery")

    def shortHelpString(self) -> str:  # noqa: N802
        return tr(
            "Downloads historical satellite imagery for a target extent using the local GEHi "
            "server and writes GeoTIFF (optionally with overviews, COG layout, and STAC JSON), "
            "GeoPackage, or MBTiles."
        )

    def initAlgorithm(self, config: dict[str, Any] | None = None) -> None:  # noqa: N802
        del config
        self.addParameter(
            QgsProcessingParameterExtent(
                self.EXTENT,
                tr("Extent"),
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.SOURCE,
                tr("Source"),
                options=[tr("Google Historical"), tr("Esri Wayback")],
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterString(
                self.DATE,
                tr("Target date (YYYY-MM-DD, r<release>, or latest)"),
                defaultValue="latest",
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.ZOOM,
                tr("Zoom level"),
                type=_NUM_INTEGER,
                defaultValue=17,
                minValue=0,
                maxValue=21,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.MATCH_POLICY,
                tr("Date match policy"),
                options=list(_MATCH_POLICIES),
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.FALLBACK_LEVELS,
                tr("Zoom fallback levels"),
                type=_NUM_INTEGER,
                defaultValue=0,
                minValue=0,
                maxValue=8,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.PACK,
                tr("Output format"),
                options=["GeoTIFF (.tif)", "GeoPackage (.gpkg)", "MBTiles (.mbtiles)"],
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.COMPRESSION,
                tr("GeoTIFF compression"),
                options=list(_COMPRESSIONS),
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterBoolean(
                self.OVERVIEWS,
                tr("Build internal overviews"),
                defaultValue=False,
            )
        )
        self.addParameter(
            QgsProcessingParameterBoolean(
                self.COG,
                tr("Create Cloud Optimized GeoTIFF (COG)"),
                defaultValue=False,
            )
        )
        self.addParameter(
            QgsProcessingParameterBoolean(
                self.STAC,
                tr("Write STAC item JSON"),
                defaultValue=False,
            )
        )
        self.addParameter(
            QgsProcessingParameterBoolean(
                self.OVERWRITE,
                tr("Overwrite existing file"),
                defaultValue=True,
            )
        )
        self.addParameter(
            QgsProcessingParameterFileDestination(
                self.OUTPUT,
                tr("Output imagery file"),
                fileFilter="GeoTIFF (*.tif *.tiff);;GeoPackage (*.gpkg);;MBTiles (*.mbtiles)",
            )
        )

    def processAlgorithm(  # noqa: N802
        self,
        parameters: dict[str, Any],
        context: Any,
        feedback: Any,
    ) -> dict[str, Any]:
        client = self._make_client()
        west, south, east, north = self._extent_to_bbox(parameters, self.EXTENT, context)
        source = _resolve_enum_value(
            _SINGLE_SOURCES,
            self.parameterAsEnum(parameters, self.SOURCE, context),
        )
        date_str = self.parameterAsString(parameters, self.DATE, context).strip() or "latest"
        zoom = self.parameterAsInt(parameters, self.ZOOM, context)
        match_policy = _resolve_enum_value(
            _MATCH_POLICIES,
            self.parameterAsEnum(parameters, self.MATCH_POLICY, context),
        )
        fallback_levels = self.parameterAsInt(parameters, self.FALLBACK_LEVELS, context)
        pack = _resolve_enum_value(
            _PACK_FORMATS,
            self.parameterAsEnum(parameters, self.PACK, context),
        )
        compression = _resolve_enum_value(
            _COMPRESSIONS,
            self.parameterAsEnum(parameters, self.COMPRESSION, context),
        )
        overviews = self.parameterAsBool(parameters, self.OVERVIEWS, context)
        cog = self.parameterAsBool(parameters, self.COG, context)
        stac = self.parameterAsBool(parameters, self.STAC, context)
        overwrite = self.parameterAsBool(parameters, self.OVERWRITE, context)
        out_path = self.parameterAsFileOutput(parameters, self.OUTPUT, context)

        if not out_path:
            raise QgsProcessingException(tr("Output imagery file path is required."))

        payload: dict[str, Any] = {
            "bbox": f"{west:.7f},{south:.7f},{east:.7f},{north:.7f}",
            "zoom": int(zoom),
            "out_path": out_path,
            "source": source,
            "date": date_str,
            "match_policy": match_policy,
            "fallback_levels": int(fallback_levels),
            "compression": compression,
            "overwrite": bool(overwrite),
            "provenance_json": True,
            "stac_json": bool(stac),
            "pack": pack,
            "overviews": bool(overviews),
            "cog": bool(cog),
            "force_no_limit": False,
        }

        try:
            client.run_job("/api/jobs/download", payload, feedback=feedback)
        except ServerHttpError as exc:
            raise QgsProcessingException(str(exc)) from exc
        except RuntimeError as exc:
            if feedback is not None and feedback.isCanceled():
                return {}
            raise QgsProcessingException(str(exc)) from exc

        return {self.OUTPUT: out_path}


class GehiCatalogAlgorithm(_BaseGehiAlgorithm):
    """Queries multi-feature historical imagery availability via `/api/jobs/catalog`."""

    INPUT = "INPUT"
    ID_FIELD = "ID_FIELD"
    SOURCE = "SOURCE"
    ZOOM = "ZOOM"
    DATE_FROM = "DATE_FROM"
    DATE_TO = "DATE_TO"
    MIN_COVERAGE = "MIN_COVERAGE"
    OUT_CSV = "OUT_CSV"
    OUT_MATRIX = "OUT_MATRIX"
    RECORD_COUNT = "RECORD_COUNT"

    def name(self) -> str:
        return "catalog"

    def displayName(self) -> str:  # noqa: N802
        return tr("Query Historical Imagery Catalog")

    def shortHelpString(self) -> str:  # noqa: N802
        return tr(
            "Scans available historical imagery dates and coverage ratios for polygon features "
            "using the local GEHi server, exporting a catalog CSV and an optional feature-by-year "
            "coverage matrix CSV."
        )

    def initAlgorithm(self, config: dict[str, Any] | None = None) -> None:  # noqa: N802
        del config
        self.addParameter(
            QgsProcessingParameterFeatureSource(
                self.INPUT,
                tr("Input polygon layer"),
                [_TYPE_VECTOR_POLYGON],
            )
        )
        self.addParameter(
            QgsProcessingParameterField(
                self.ID_FIELD,
                tr("Feature ID field"),
                parentLayerParameterName=self.INPUT,
                type=_FIELD_ANY,
                optional=True,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.SOURCE,
                tr("Source"),
                options=[tr("Google + Esri"), tr("Google Historical"), tr("Esri Wayback")],
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.ZOOM,
                tr("Zoom level"),
                type=_NUM_INTEGER,
                defaultValue=17,
                minValue=0,
                maxValue=21,
            )
        )
        self.addParameter(
            QgsProcessingParameterString(
                self.DATE_FROM,
                tr("Start date (YYYY-MM-DD, optional)"),
                defaultValue="",
                optional=True,
            )
        )
        self.addParameter(
            QgsProcessingParameterString(
                self.DATE_TO,
                tr("End date (YYYY-MM-DD, optional)"),
                defaultValue="",
                optional=True,
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.MIN_COVERAGE,
                tr("Minimum coverage ratio"),
                type=_NUM_DOUBLE,
                defaultValue=0.8,
                minValue=0.0,
                maxValue=1.0,
            )
        )
        self.addParameter(
            QgsProcessingParameterFileDestination(
                self.OUT_CSV,
                tr("Catalog CSV"),
                fileFilter="CSV files (*.csv)",
            )
        )
        self.addParameter(
            QgsProcessingParameterFileDestination(
                self.OUT_MATRIX,
                tr("Coverage matrix CSV (optional)"),
                fileFilter="CSV files (*.csv)",
                optional=True,
                createByDefault=False,
            )
        )
        self.addOutput(
            QgsProcessingOutputNumber(
                self.RECORD_COUNT,
                tr("Catalog record count"),
            )
        )

    def processAlgorithm(  # noqa: N802
        self,
        parameters: dict[str, Any],
        context: Any,
        feedback: Any,
    ) -> dict[str, Any]:
        client = self._make_client()
        source_layer = self.parameterAsSource(parameters, self.INPUT, context)
        if source_layer is None:
            raise QgsProcessingException(tr("Invalid input polygon layer."))

        id_field = self.parameterAsString(parameters, self.ID_FIELD, context).strip()
        source = _resolve_enum_value(
            _CATALOG_SOURCES,
            self.parameterAsEnum(parameters, self.SOURCE, context),
        )
        zoom = self.parameterAsInt(parameters, self.ZOOM, context)
        date_from = self.parameterAsString(parameters, self.DATE_FROM, context).strip() or None
        date_to = self.parameterAsString(parameters, self.DATE_TO, context).strip() or None
        min_coverage = self.parameterAsDouble(parameters, self.MIN_COVERAGE, context)
        out_csv = self.parameterAsFileOutput(parameters, self.OUT_CSV, context)
        out_matrix = self.parameterAsFileOutput(parameters, self.OUT_MATRIX, context)

        if not out_csv:
            raise QgsProcessingException(tr("Catalog CSV output path is required."))

        try:
            features = source_to_inline_features(
                source_layer,
                id_field,
                context.transformContext(),
                feedback=feedback,
            )
        except RuntimeError as exc:
            if feedback is not None and feedback.isCanceled():
                return {}
            raise QgsProcessingException(str(exc)) from exc

        if not features:
            raise QgsProcessingException(tr("Input layer contains no valid polygon features."))

        payload: dict[str, Any] = {
            "features": features,
            "zoom": int(zoom),
            "source": source,
            "date_from": date_from,
            "date_to": date_to,
            "min_coverage": float(min_coverage),
            "fallback_levels": 0,
        }

        try:
            result = client.run_job("/api/jobs/catalog", payload, feedback=feedback)
        except ServerHttpError as exc:
            raise QgsProcessingException(str(exc)) from exc
        except RuntimeError as exc:
            if feedback is not None and feedback.isCanceled():
                return {}
            raise QgsProcessingException(str(exc)) from exc

        raw_records = result.get("records")
        if raw_records is None:
            raw_records = result.get("entries")
        records = raw_records if isinstance(raw_records, list) else []

        record_count = write_catalog_csv(records, out_csv)
        if out_matrix:
            write_coverage_matrix_csv(records, out_matrix)

        return {
            self.OUT_CSV: out_csv,
            self.OUT_MATRIX: out_matrix or "",
            self.RECORD_COUNT: record_count,
        }


class GehiBatchAlgorithm(_BaseGehiAlgorithm):
    """Batch-downloads historical imagery for polygon features and dates via `/api/jobs/batch`."""

    INPUT = "INPUT"
    ID_FIELD = "ID_FIELD"
    SOURCE = "SOURCE"
    DATES = "DATES"
    ZOOM = "ZOOM"
    MATCH_POLICY = "MATCH_POLICY"
    FALLBACK_LEVELS = "FALLBACK_LEVELS"
    COMPRESSION = "COMPRESSION"
    OVERWRITE = "OVERWRITE"
    OUT_DIR = "OUT_DIR"
    TASK_COUNT = "TASK_COUNT"

    def name(self) -> str:
        return "batch"

    def displayName(self) -> str:  # noqa: N802
        return tr("Batch Download by Polygons")

    def shortHelpString(self) -> str:  # noqa: N802
        return tr(
            "Downloads historical satellite imagery for every polygon feature and target date "
            "using the local GEHi server batch engine."
        )

    def initAlgorithm(self, config: dict[str, Any] | None = None) -> None:  # noqa: N802
        del config
        self.addParameter(
            QgsProcessingParameterFeatureSource(
                self.INPUT,
                tr("Input polygon layer"),
                [_TYPE_VECTOR_POLYGON],
            )
        )
        self.addParameter(
            QgsProcessingParameterField(
                self.ID_FIELD,
                tr("Feature ID field"),
                parentLayerParameterName=self.INPUT,
                type=_FIELD_ANY,
                optional=True,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.SOURCE,
                tr("Source"),
                options=[tr("Google Historical"), tr("Esri Wayback")],
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterString(
                self.DATES,
                tr("Target dates (comma-separated, e.g. 2020-06-01,2024-06-01 or latest)"),
                defaultValue="latest",
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.ZOOM,
                tr("Zoom level"),
                type=_NUM_INTEGER,
                defaultValue=17,
                minValue=0,
                maxValue=21,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.MATCH_POLICY,
                tr("Date match policy"),
                options=list(_MATCH_POLICIES),
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.FALLBACK_LEVELS,
                tr("Zoom fallback levels"),
                type=_NUM_INTEGER,
                defaultValue=0,
                minValue=0,
                maxValue=8,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.COMPRESSION,
                tr("GeoTIFF compression"),
                options=list(_COMPRESSIONS),
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterBoolean(
                self.OVERWRITE,
                tr("Overwrite existing files"),
                defaultValue=True,
            )
        )
        self.addParameter(
            QgsProcessingParameterFolderDestination(
                self.OUT_DIR,
                tr("Output directory"),
            )
        )
        self.addOutput(
            QgsProcessingOutputNumber(
                self.TASK_COUNT,
                tr("Batch task count"),
            )
        )

    def processAlgorithm(  # noqa: N802
        self,
        parameters: dict[str, Any],
        context: Any,
        feedback: Any,
    ) -> dict[str, Any]:
        client = self._make_client()
        source_layer = self.parameterAsSource(parameters, self.INPUT, context)
        if source_layer is None:
            raise QgsProcessingException(tr("Invalid input polygon layer."))

        id_field = self.parameterAsString(parameters, self.ID_FIELD, context).strip()
        source = _resolve_enum_value(
            _SINGLE_SOURCES,
            self.parameterAsEnum(parameters, self.SOURCE, context),
        )
        dates_raw = self.parameterAsString(parameters, self.DATES, context)
        dates = [part.strip() for part in dates_raw.split(",") if part.strip()]
        if not dates:
            dates = ["latest"]
        zoom = self.parameterAsInt(parameters, self.ZOOM, context)
        match_policy = _resolve_enum_value(
            _MATCH_POLICIES,
            self.parameterAsEnum(parameters, self.MATCH_POLICY, context),
        )
        fallback_levels = self.parameterAsInt(parameters, self.FALLBACK_LEVELS, context)
        compression = _resolve_enum_value(
            _COMPRESSIONS,
            self.parameterAsEnum(parameters, self.COMPRESSION, context),
        )
        overwrite = self.parameterAsBool(parameters, self.OVERWRITE, context)
        out_dir = self.parameterAsString(parameters, self.OUT_DIR, context).strip()

        if not out_dir:
            raise QgsProcessingException(tr("Output directory is required."))
        Path(out_dir).mkdir(parents=True, exist_ok=True)

        try:
            features = source_to_inline_features(
                source_layer,
                id_field,
                context.transformContext(),
                feedback=feedback,
            )
        except RuntimeError as exc:
            if feedback is not None and feedback.isCanceled():
                return {}
            raise QgsProcessingException(str(exc)) from exc

        if not features:
            raise QgsProcessingException(tr("Input layer contains no valid polygon features."))

        tasks = build_batch_tasks_for_features(
            features,
            zoom=int(zoom),
            source=source,
            dates=dates,
            out_dir=out_dir,
            match_policy=match_policy,
            fallback_levels=int(fallback_levels),
            compression=compression,
            overwrite=bool(overwrite),
        )
        if not tasks:
            raise QgsProcessingException(tr("No valid batch download tasks could be generated."))

        payload: dict[str, Any] = {
            "tasks": tasks,
            "job_dir": out_dir,
            "max_active_tasks": 2,
        }

        try:
            client.run_job("/api/jobs/batch", payload, feedback=feedback)
        except ServerHttpError as exc:
            raise QgsProcessingException(str(exc)) from exc
        except RuntimeError as exc:
            if feedback is not None and feedback.isCanceled():
                return {}
            raise QgsProcessingException(str(exc)) from exc

        return {
            self.OUT_DIR: out_dir,
            self.TASK_COUNT: len(tasks),
        }


class GehiQaGridAlgorithm(_BaseGehiAlgorithm):
    """Generates a WGS84 polygon vector layer describing per-tile QA metadata via `/api/qa-grid`."""

    EXTENT = "EXTENT"
    SOURCE = "SOURCE"
    DATE = "DATE"
    ZOOM = "ZOOM"
    MATCH_POLICY = "MATCH_POLICY"
    FALLBACK_LEVELS = "FALLBACK_LEVELS"
    OUTPUT = "OUTPUT"

    def name(self) -> str:
        return "qa_grid"

    def displayName(self) -> str:  # noqa: N802
        return tr("Generate Tile QA Grid")

    def shortHelpString(self) -> str:  # noqa: N802
        return tr(
            "Inspects per-tile resolution, actual capture date, fallback depth, and imagery "
            "provider across an extent via the local GEHi server without downloading imagery "
            "tiles, outputting a WGS84 polygon vector layer."
        )

    def initAlgorithm(self, config: dict[str, Any] | None = None) -> None:  # noqa: N802
        del config
        self.addParameter(
            QgsProcessingParameterExtent(
                self.EXTENT,
                tr("Extent"),
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.SOURCE,
                tr("Source"),
                options=[tr("Google Historical"), tr("Esri Wayback")],
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterString(
                self.DATE,
                tr("Target date (YYYY-MM-DD, r<release>, or latest)"),
                defaultValue="latest",
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.ZOOM,
                tr("Zoom level"),
                type=_NUM_INTEGER,
                defaultValue=17,
                minValue=0,
                maxValue=21,
            )
        )
        self.addParameter(
            QgsProcessingParameterEnum(
                self.MATCH_POLICY,
                tr("Date match policy"),
                options=list(_MATCH_POLICIES),
                defaultValue=0,
            )
        )
        self.addParameter(
            QgsProcessingParameterNumber(
                self.FALLBACK_LEVELS,
                tr("Zoom fallback levels"),
                type=_NUM_INTEGER,
                defaultValue=6,
                minValue=0,
                maxValue=8,
            )
        )
        self.addParameter(
            QgsProcessingParameterFeatureSink(
                self.OUTPUT,
                tr("Tile QA grid"),
                type=_TYPE_VECTOR_POLYGON,
            )
        )

    def processAlgorithm(  # noqa: N802
        self,
        parameters: dict[str, Any],
        context: Any,
        feedback: Any,
    ) -> dict[str, Any]:
        client = self._make_client()
        west, south, east, north = self._extent_to_bbox(parameters, self.EXTENT, context)
        source = _resolve_enum_value(
            _SINGLE_SOURCES,
            self.parameterAsEnum(parameters, self.SOURCE, context),
        )
        date_str = self.parameterAsString(parameters, self.DATE, context).strip() or "latest"
        zoom = self.parameterAsInt(parameters, self.ZOOM, context)
        match_policy = _resolve_enum_value(
            _MATCH_POLICIES,
            self.parameterAsEnum(parameters, self.MATCH_POLICY, context),
        )
        fallback_levels = self.parameterAsInt(parameters, self.FALLBACK_LEVELS, context)

        if feedback is not None and feedback.isCanceled():
            return {}

        try:
            resp = client.get_json(
                "/api/qa-grid",
                params={
                    "bbox": f"{west:.7f},{south:.7f},{east:.7f},{north:.7f}",
                    "z": int(zoom),
                    "source": source,
                    "date": date_str,
                    "policy": match_policy,
                    "fallback": int(fallback_levels),
                },
            )
        except ServerHttpError as exc:
            raise QgsProcessingException(str(exc)) from exc

        qa_grid = resp.get("qa_grid")
        geojson = qa_grid.get("geojson") if isinstance(qa_grid, dict) else None
        raw_features = geojson.get("features") if isinstance(geojson, dict) else []
        if not isinstance(raw_features, list):
            raw_features = []

        fields = QgsFields()
        fields.append(_make_field("tile_id", "string"))
        fields.append(_make_field("status", "string"))
        fields.append(_make_field("actual_date", "string"))
        fields.append(_make_field("date_diff_days", "int"))
        fields.append(_make_field("got_level", "int"))
        fields.append(_make_field("fallback_depth", "int"))
        fields.append(_make_field("provider", "string"))
        fields.append(_make_field("is_default", "bool"))
        fields.append(_make_field("release_num", "int"))

        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        sink, dest_id = self.parameterAsSink(
            parameters,
            self.OUTPUT,
            context,
            fields,
            _WKB_POLYGON,
            wgs84,
        )
        if sink is None:
            raise QgsProcessingException(tr("Could not create output feature sink for Tile QA grid."))

        total = len(raw_features)
        for idx, item in enumerate(raw_features):
            if feedback is not None and feedback.isCanceled():
                return {}
            if not isinstance(item, dict):
                continue
            geom_dict = item.get("geometry")
            if not isinstance(geom_dict, dict):
                continue
            qgs_geom = _geojson_polygon_to_qgs_geometry(geom_dict)
            if qgs_geom.isEmpty():
                continue

            props = item.get("properties")
            if not isinstance(props, dict):
                props = {}

            tile_id = str(props.get("tile_path") or props.get("got_tile_path") or "")
            status = _classify_qa_status(props)
            actual_date = str(props.get("actual_date") or "")
            date_diff_days = _parse_int_or_none(props.get("date_diff_days"))
            got_level = _parse_int_or_none(props.get("got_level"))
            fallback_depth = _parse_int_or_none(props.get("fallback_depth"))
            if fallback_depth is None:
                fallback_depth = 0
            provider_raw = props.get("copyright")
            if provider_raw is None and props.get("provider_id") is not None:
                provider_raw = str(props.get("provider_id"))
            provider = str(provider_raw or "")
            is_default = bool(props.get("is_default_layer", False))
            release_num = _parse_int_or_none(props.get("release_num"))

            feat = QgsFeature(fields)
            feat.setGeometry(qgs_geom)
            feat.setAttributes(
                [
                    tile_id,
                    status,
                    actual_date,
                    date_diff_days,
                    got_level,
                    fallback_depth,
                    provider,
                    is_default,
                    release_num,
                ]
            )
            sink.addFeature(feat, _SINK_FAST_INSERT)

            if feedback is not None and total > 0:
                feedback.setProgress(((idx + 1) / total) * 100.0)

        return {self.OUTPUT: dest_id}
