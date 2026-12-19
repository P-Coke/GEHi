"""QGIS Processing Toolbox provider and algorithms for GEHi Historical Imagery."""

from __future__ import annotations

from .http_client import (
    CATALOG_CSV_COLUMNS,
    ServerHttpError,
    SyncGehiHttpClient,
    build_batch_tasks_for_features,
    extent_to_wgs84_bbox,
    source_to_inline_features,
    write_catalog_csv,
    write_coverage_matrix_csv,
)

try:
    from .algorithms import (
        GehiBatchAlgorithm,
        GehiCatalogAlgorithm,
        GehiDownloadAlgorithm,
        GehiQaGridAlgorithm,
    )
    from .provider import GehiProcessingProvider
except ImportError:  # pragma: no cover - allows standalone http_client tests outside QGIS
    GehiBatchAlgorithm = None  # type: ignore[assignment,misc]
    GehiCatalogAlgorithm = None  # type: ignore[assignment,misc]
    GehiDownloadAlgorithm = None  # type: ignore[assignment,misc]
    GehiQaGridAlgorithm = None  # type: ignore[assignment,misc]
    GehiProcessingProvider = None  # type: ignore[assignment,misc]

__all__ = [
    "CATALOG_CSV_COLUMNS",
    "GehiBatchAlgorithm",
    "GehiCatalogAlgorithm",
    "GehiDownloadAlgorithm",
    "GehiProcessingProvider",
    "GehiQaGridAlgorithm",
    "ServerHttpError",
    "SyncGehiHttpClient",
    "build_batch_tasks_for_features",
    "extent_to_wgs84_bbox",
    "source_to_inline_features",
    "write_catalog_csv",
    "write_coverage_matrix_csv",
]
