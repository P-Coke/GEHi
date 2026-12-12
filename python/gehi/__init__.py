"""High-performance Rust + Python client for Google Earth & Esri Wayback historical imagery."""

from __future__ import annotations

from typing import Any

from ._gehi import (
    BudgetExceededError,
    CancelledError,
    Client,
    GehiError,
    InvalidInputError,
    IoError,
    NetworkError,
    NoDataError,
    ProtocolError,
    RateLimitedError,
    __version__,
    aoi_to_tiles,
    export_stac,
    lonlat_to_tile,
    read_features,
    tile_from_path,
    tile_from_row_col,
    tiles_to_packet_prefixes,
)


def _to_json_primitive(val: Any) -> Any:
    if val is None or isinstance(val, (bool, int, float, str)):
        return val
    # Handle numpy/pandas scalar types cleanly without requiring pandas/numpy at import time
    item = getattr(val, "item", None)
    if callable(item):
        try:
            return item()
        except Exception:
            pass
    if isinstance(val, (list, tuple)):
        return [_to_json_primitive(v) for v in val]
    if isinstance(val, dict):
        return {str(k): _to_json_primitive(v) for k, v in val.items()}
    return str(val)


def features_from_geodataframe(
    gdf: Any,
    id_field: str | None = None,
) -> list[dict[str, Any]]:
    """Converts a GeoPandas ``GeoDataFrame`` into GEHi feature dicts (auto-reprojected to EPSG:4326).

    The returned list has the exact same schema as :func:`read_features` and can be passed
    directly into :meth:`Client.query_catalog`, :meth:`Client.compile_selection`, and
    :meth:`Client.compile_from_catalog_csv`.
    """
    if not hasattr(gdf, "geometry"):
        raise InvalidInputError(
            "Expected a GeoDataFrame with a .geometry attribute"
        )

    crs = getattr(gdf, "crs", None)
    if crs is not None:
        try:
            epsg = crs.to_epsg() if hasattr(crs, "to_epsg") else None
        except Exception:
            epsg = None
        if epsg != 4326 and hasattr(gdf, "to_crs"):
            gdf = gdf.to_crs("EPSG:4326")

    geom_col = getattr(getattr(gdf, "geometry", None), "name", "geometry")
    features: list[dict[str, Any]] = []

    for idx, (_, row) in enumerate(gdf.iterrows()):
        geom = row[geom_col]
        if geom is None or getattr(geom, "is_empty", False):
            continue

        props: dict[str, Any] = {}
        for col in gdf.columns:
            if col == geom_col:
                continue
            val = row[col]
            # Convert NaN / pd.NA to None
            if val is None or (isinstance(val, float) and val != val):
                props[str(col)] = None
            else:
                try:
                    # Handle pandas NA / NaT without importing pandas
                    if str(type(val).__name__) in ("NAType", "NaTType"):
                        props[str(col)] = None
                        continue
                except Exception:
                    pass
                props[str(col)] = _to_json_primitive(val)

        feat_id: str | None = None
        if id_field is not None and id_field in props and props[id_field] is not None:
            candidate = str(props[id_field]).strip()
            if candidate:
                feat_id = candidate
        if feat_id is None:
            for fallback_key in ("id", "fid", "name", "sample_id"):
                if fallback_key in props and props[fallback_key] is not None:
                    candidate = str(props[fallback_key]).strip()
                    if candidate:
                        feat_id = candidate
                        break
        if feat_id is None:
            feat_id = f"feature_{idx:04d}"

        west, south, east, north = geom.bounds
        features.append(
            {
                "id": feat_id,
                "properties": props,
                "bounds": {
                    "west": float(west),
                    "south": float(south),
                    "east": float(east),
                    "north": float(north),
                },
                "geometry": geom.__geo_interface__,
            }
        )

    return features


__all__ = [
    "__version__",
    "Client",
    "GehiError",
    "InvalidInputError",
    "NoDataError",
    "BudgetExceededError",
    "RateLimitedError",
    "NetworkError",
    "ProtocolError",
    "IoError",
    "CancelledError",
    "lonlat_to_tile",
    "tile_from_path",
    "tile_from_row_col",
    "aoi_to_tiles",
    "tiles_to_packet_prefixes",
    "read_features",
    "export_stac",
    "features_from_geodataframe",
]
