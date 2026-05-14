from __future__ import annotations

from io import BytesIO
from pathlib import Path

from .catalog import catalog_session
from .config import AppConfig
from .google_earth import TILE_SIZE, Tile
from .pack_store import PackStore
from .workspace import Workspace


def _pixel_x(lon: float, zoom: int) -> float:
    return (lon + 180.0) / 360.0 * (1 << zoom) * TILE_SIZE


def _pixel_y_from_top(lat: float, zoom: int) -> float:
    return (180.0 - lat) / 360.0 * (1 << zoom) * TILE_SIZE


def _tiles_for_bbox(min_lat: float, min_lon: float, max_lat: float, max_lon: float, zoom: int):
    min_row = Tile.latlong_to_rowcol(min_lat, zoom)
    max_row = Tile.latlong_to_rowcol(max_lat, zoom)
    min_col = Tile.latlong_to_rowcol(min_lon, zoom)
    max_col = Tile.latlong_to_rowcol(max_lon, zoom)
    tiles = [Tile.create(row, col, zoom) for row in range(max_row, min_row - 1, -1) for col in range(min_col, max_col + 1)]
    return tiles, min_row, max_row, min_col, max_col


def _sanitize_table_name(imagery_date: str) -> str:
    return f"d{imagery_date.replace('/', '')}"


def _output_stem(sample_id: str, imagery_date: str, zoom: int) -> str:
    return f"{sample_id}_{imagery_date.replace('/', '')}_z{zoom}"


def _build_raster_for_sample_date_zoom(workspace: Workspace, config: AppConfig, *, sample_id: str, imagery_date: str, zoom: int):
    import numpy as np
    from PIL import Image
    from rasterio.transform import from_origin

    sample = workspace.sample_map().get(sample_id)
    if sample is None:
        raise KeyError(f"unknown sample_id={sample_id}")
    bbox = sample["bbox"]
    min_lat = float(bbox["min_lat"])
    min_lon = float(bbox["min_lon"])
    max_lat = float(bbox["max_lat"])
    max_lon = float(bbox["max_lon"])
    tiles, min_row, max_row, min_col, max_col = _tiles_for_bbox(min_lat, min_lon, max_lat, max_lon, zoom)
    tile_index = {tile.path: tile for tile in tiles}
    with catalog_session(workspace.paths.catalog_db_path) as conn:
        rows = conn.execute(
            """
            SELECT sh.tile_path, sh.object_id
            FROM tile_sample_hits sh
            JOIN tile_entries te
              ON te.object_id = sh.object_id
             AND te.zoom = sh.zoom
             AND te.tile_path = sh.tile_path
             AND te.actual_date = sh.actual_date
            WHERE sh.sample_id=? AND sh.zoom=? AND sh.actual_date=?
            """,
            (sample_id, zoom, imagery_date),
        ).fetchall()
        refs = {str(row["tile_path"]): str(row["object_id"]) for row in rows}
        if not refs:
            raise RuntimeError(f"no tiles for {sample_id} {imagery_date} z{zoom}")
        store = PackStore(pack_root=workspace.paths.packs_dir, soft_limit_mb=config.storage.pack_soft_limit_mb)
        mosaic_width = (max_col - min_col + 1) * TILE_SIZE
        mosaic_height = (max_row - min_row + 1) * TILE_SIZE
        mosaic = np.zeros((3, mosaic_height, mosaic_width), dtype=np.uint8)
        coverage_mask = np.zeros((mosaic_height, mosaic_width), dtype=np.uint8)
        tile_count = 0
        for tile_path, object_id in refs.items():
            tile = tile_index.get(tile_path)
            if tile is None:
                continue
            payload = store.read_bytes(conn, object_id)
            image = Image.open(BytesIO(payload))
            tile_array = np.asarray(image.convert("RGB"), dtype=np.uint8)
            x = (tile.column - min_col) * TILE_SIZE
            y = (max_row - tile.row) * TILE_SIZE
            mosaic[:, y : y + TILE_SIZE, x : x + TILE_SIZE] = np.moveaxis(tile_array, 2, 0)
            coverage_mask[y : y + TILE_SIZE, x : x + TILE_SIZE] = 255
            tile_count += 1
    total_px = (1 << zoom) * TILE_SIZE
    left = _pixel_x(min_lon, zoom) - min_col * TILE_SIZE
    right = _pixel_x(max_lon, zoom) - min_col * TILE_SIZE
    top_global = _pixel_y_from_top(max_lat, zoom)
    bottom_global = _pixel_y_from_top(min_lat, zoom)
    mosaic_top_global = _pixel_y_from_top((max_row + 1) * 360.0 / (1 << zoom) - 180.0, zoom)
    top = top_global - mosaic_top_global
    bottom = bottom_global - mosaic_top_global
    left_i = max(0, round(left))
    right_i = min(mosaic_width, round(right))
    top_i = max(0, round(top))
    bottom_i = min(mosaic_height, round(bottom))
    crop = mosaic[:, top_i:bottom_i, left_i:right_i]
    crop_mask = coverage_mask[top_i:bottom_i, left_i:right_i]
    pixel_size = 360.0 / total_px
    transform = from_origin(min_lon, max_lat, pixel_size, pixel_size)
    return crop, crop_mask, transform, tile_count


def _iter_sample_dates(workspace: Workspace, *, zoom: int, sample_ids: list[str] | None) -> dict[str, list[str]]:
    with catalog_session(workspace.paths.catalog_db_path) as conn:
        params: list[object] = [zoom]
        where = ["zoom=?"]
        if sample_ids:
            placeholders = ",".join("?" for _ in sample_ids)
            where.append(f"sample_id IN ({placeholders})")
            params.extend(sample_ids)
        rows = conn.execute(
            f"SELECT DISTINCT sample_id, actual_date FROM tile_sample_hits WHERE {' AND '.join(where)} ORDER BY sample_id, actual_date",
            tuple(params),
        ).fetchall()
    result: dict[str, list[str]] = {}
    for row in rows:
        result.setdefault(str(row["sample_id"]), []).append(str(row["actual_date"]))
    return result


def export_geopackages(
    config: AppConfig,
    workspace: Workspace,
    *,
    zooms: list[int],
    sample_ids: list[str] | None = None,
    limit_samples: int = 0,
    limit_dates_per_sample: int = 0,
    replace: bool = False,
) -> list[tuple[int, str, Path, int]]:
    import rasterio

    output_root = workspace.paths.output_dir / "sample_geopackages"
    output_root.mkdir(parents=True, exist_ok=True)
    exports: list[tuple[int, str, Path, int]] = []
    for zoom in zooms:
        sample_dates = _iter_sample_dates(workspace, zoom=zoom, sample_ids=sample_ids)
        sample_items = sorted(sample_dates.items())
        if limit_samples > 0:
            sample_items = sample_items[: limit_samples]
        for sample_id, dates in sample_items:
            if limit_dates_per_sample > 0:
                dates = dates[: limit_dates_per_sample]
            gpkg_dir = output_root / f"z{zoom}"
            gpkg_dir.mkdir(parents=True, exist_ok=True)
            gpkg_path = gpkg_dir / f"{sample_id}_z{zoom}.gpkg"
            if replace and gpkg_path.exists():
                gpkg_path.unlink()
            first_table = not gpkg_path.exists()
            written = 0
            for imagery_date in dates:
                raster, _mask, transform, tile_count = _build_raster_for_sample_date_zoom(
                    workspace,
                    config,
                    sample_id=sample_id,
                    imagery_date=imagery_date,
                    zoom=zoom,
                )
                open_kwargs = dict(
                    driver="GPKG",
                    height=raster.shape[1],
                    width=raster.shape[2],
                    count=3,
                    dtype="uint8",
                    crs="EPSG:4326",
                    transform=transform,
                    RASTER_TABLE=_sanitize_table_name(imagery_date),
                    BLOCKSIZE=256,
                    TILE_FORMAT="JPEG",
                    QUALITY=int(config.export.gpkg_quality),
                )
                if not first_table:
                    open_kwargs["APPEND_SUBDATASET"] = "YES"
                with rasterio.open(gpkg_path, "w", **open_kwargs) as dst:
                    dst.write(raster)
                    dst.update_tags(sample_id=sample_id, imagery_date=imagery_date, zoom=zoom, tile_count=tile_count)
                first_table = False
                written += 1
            exports.append((zoom, sample_id, gpkg_path, written))
    return exports


def export_geotiffs(
    config: AppConfig,
    workspace: Workspace,
    *,
    zooms: list[int],
    sample_ids: list[str] | None = None,
    limit_samples: int = 0,
    limit_dates_per_sample: int = 0,
    replace: bool = False,
    compress: str | None = None,
    jpeg_quality: int | None = None,
    predictor: int | None = None,
    zlevel: int | None = None,
) -> list[tuple[int, str, Path, int]]:
    import rasterio

    output_root = workspace.paths.output_dir / "sample_geotiffs"
    output_root.mkdir(parents=True, exist_ok=True)
    compress_value = str(compress or config.export.tif_compress).lower()
    if compress_value not in {"jpeg", "lzw", "deflate", "none"}:
        raise ValueError(f"unsupported tif compress: {compress_value}")
    jpg_quality_value = int(jpeg_quality or config.export.tif_jpeg_quality)
    predictor_value = int(predictor if predictor is not None else config.export.tif_predictor)
    zlevel_value = int(zlevel if zlevel is not None else config.export.tif_zlevel)

    exports: list[tuple[int, str, Path, int]] = []
    for zoom in zooms:
        sample_dates = _iter_sample_dates(workspace, zoom=zoom, sample_ids=sample_ids)
        sample_items = sorted(sample_dates.items())
        if limit_samples > 0:
            sample_items = sample_items[: limit_samples]
        for sample_id, dates in sample_items:
            if limit_dates_per_sample > 0:
                dates = dates[: limit_dates_per_sample]
            tif_dir = output_root / f"z{zoom}"
            tif_dir.mkdir(parents=True, exist_ok=True)
            written = 0
            last_path = tif_dir / f"{sample_id}_z{zoom}.tif"
            for imagery_date in dates:
                tif_path = tif_dir / f"{_output_stem(sample_id, imagery_date, zoom)}.tif"
                last_path = tif_path
                if replace and tif_path.exists():
                    tif_path.unlink()
                raster, mask, transform, tile_count = _build_raster_for_sample_date_zoom(
                    workspace,
                    config,
                    sample_id=sample_id,
                    imagery_date=imagery_date,
                    zoom=zoom,
                )
                open_kwargs = dict(
                    driver="GTiff",
                    height=raster.shape[1],
                    width=raster.shape[2],
                    count=3,
                    dtype="uint8",
                    crs="EPSG:4326",
                    transform=transform,
                    BIGTIFF="IF_SAFER",
                )
                if compress_value != "none":
                    open_kwargs["compress"] = compress_value
                if compress_value == "jpeg":
                    open_kwargs.update(
                        {
                            "photometric": "ycbcr",
                            "interleave": "pixel",
                            "tiled": True,
                            "blockxsize": 256,
                            "blockysize": 256,
                            "JPEG_QUALITY": jpg_quality_value,
                        }
                    )
                elif compress_value in {"lzw", "deflate"}:
                    open_kwargs.update(
                        {
                            "tiled": True,
                            "blockxsize": 256,
                            "blockysize": 256,
                        }
                    )
                    if predictor_value > 0:
                        open_kwargs["predictor"] = predictor_value
                    if compress_value == "deflate":
                        open_kwargs["zlevel"] = zlevel_value
                with rasterio.open(tif_path, "w", **open_kwargs) as dst:
                    dst.write(raster)
                    dst.write_mask(mask)
                    dst.update_tags(
                        sample_id=sample_id,
                        imagery_date=imagery_date,
                        zoom=zoom,
                        tile_count=tile_count,
                    )
                written += 1
            exports.append((zoom, sample_id, last_path, written))
    return exports


def export_jpegs(
    config: AppConfig,
    workspace: Workspace,
    *,
    zooms: list[int],
    sample_ids: list[str] | None = None,
    limit_samples: int = 0,
    limit_dates_per_sample: int = 0,
    replace: bool = False,
    quality: int | None = None,
    optimize: bool | None = None,
    progressive: bool | None = None,
) -> list[tuple[int, str, Path, int]]:
    import numpy as np
    from PIL import Image

    output_root = workspace.paths.output_dir / "sample_jpegs"
    output_root.mkdir(parents=True, exist_ok=True)
    quality_value = int(quality or config.export.jpg_quality)
    optimize_value = config.export.jpg_optimize if optimize is None else bool(optimize)
    progressive_value = config.export.jpg_progressive if progressive is None else bool(progressive)

    exports: list[tuple[int, str, Path, int]] = []
    for zoom in zooms:
        sample_dates = _iter_sample_dates(workspace, zoom=zoom, sample_ids=sample_ids)
        sample_items = sorted(sample_dates.items())
        if limit_samples > 0:
            sample_items = sample_items[: limit_samples]
        for sample_id, dates in sample_items:
            if limit_dates_per_sample > 0:
                dates = dates[: limit_dates_per_sample]
            jpg_dir = output_root / f"z{zoom}"
            jpg_dir.mkdir(parents=True, exist_ok=True)
            written = 0
            last_path = jpg_dir / f"{sample_id}_z{zoom}.jpg"
            for imagery_date in dates:
                jpg_path = jpg_dir / f"{_output_stem(sample_id, imagery_date, zoom)}.jpg"
                last_path = jpg_path
                if replace and jpg_path.exists():
                    jpg_path.unlink()
                raster, _mask, _transform, tile_count = _build_raster_for_sample_date_zoom(
                    workspace,
                    config,
                    sample_id=sample_id,
                    imagery_date=imagery_date,
                    zoom=zoom,
                )
                image = Image.fromarray(np.moveaxis(raster, 0, 2), mode="RGB")
                image.save(
                    jpg_path,
                    format="JPEG",
                    quality=quality_value,
                    optimize=optimize_value,
                    progressive=progressive_value,
                )
                written += 1
            exports.append((zoom, sample_id, last_path, written))
    return exports
