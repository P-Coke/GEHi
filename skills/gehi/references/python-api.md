# GEHi v1.1 Python SDK Cheat Sheet

Native PyO3 (`abi3-py39`) wheel exposing `gehi.Client`, multi-format vector readers, STAC 1.0.0 export, offline Keyhole math, NumPy zero-copy arrays, and typed exceptions (`python/gehi/_gehi.pyi`).

## Client Setup & Input Conventions

- **Context manager**: Always use `with gehi.Client(...) as client:` (or call `client.close()` / `client.flush()`).
- **Constructor defaults**: `Client(cache_dir=None, cache_mode="meta", proxies=None, proxy_file=None, include_direct=False, direct=None, connections=8, min_concurrency=16, initial_concurrency=48, max_concurrency=512, max_cache_gb=10.0, timeout_secs=30.0, default_max_tiles=5000, max_raster_mb=512)`.
- **Polymorphic `aoi`**: `(w, s, e, n)` tuple/sequence, GeoJSON `dict`, WKT string, vector file path (`.geojson`, `.shp`, `.gpkg`, `.kml`, `.kmz`, `.wkt`), or any `__geo_interface__` object (Shapely/GeoPandas).
- **Multi-feature readers**:
  - `gehi.read_features(path, id_field=None) -> list[FeatureDict]` (auto-reprojects to `EPSG:4326`).
  - `gehi.features_from_geodataframe(gdf, id_field=None) -> list[FeatureDict]` (auto-reprojects GeoPandas `GeoDataFrame` to `EPSG:4326`).
- **Polymorphic `date`**: `"YYYY-MM-DD"`, `"latest"`, `datetime.date`, `datetime.datetime`, packed `int`, or `None` (`latest`).
- **`match_policy`**: `"exact" | "on_or_before" | "closest_before" | "closest" | "on_or_after" | "closest_after"`.
- **Sources & packaging**:
  - `source="google" | "wayback" | "all"` (`Client` shares a single `EgressPool` & `CacheManager` across Google Earth & Esri Wayback; Wayback uses 2D block `tilemap` discovery with real `coverage_ratio`, `metadataLayerUrl` real capture metadata, and cross-row sliding-window downloads; `plan`, `read_array`, `dump_tiles`, and `download_geotiff` support `source="google" | "wayback"`).
  - `pack="tif" | "gpkg" | "mbtiles"`, `compression="jpeg_passthrough" | "deflate" | "zstd" | "lzw" | "jpeg" | "none"` (default `"jpeg_passthrough"` for both Google & Wayback snaps to 256px tile bounds for zero-decode/zero-reencode GeoTIFF and auto-falls back to `"deflate"` when `alpha`/`clip_aoi`/`target_crs`/`fallback_levels`/`preview_png` is active).
  - GeoTIFF reports always include `effective_compression` and `grid_snapped_to_tiles`.
  - Unified defaults across CLI & SDK: `alpha=False`, `fallback_levels=0`, `max_raster_mb=512`, BBR cross-session warm-start in `meta.sqlite`, and Goodput-RTT joint routing.

## Tier 1 — High-Level Business API

| Method | Purpose |
| :--- | :--- |
| `client.doctor() -> dict` | Probe `dbRoot.v5`, egresses, cache stats, and `gdalwarp`. |
| `client.query_point(lon, lat, min_zoom, max_zoom=None, fallback_levels=0, source="google") -> dict` | Discover capture dates at a point (`lon` first!). |
| `client.query_availability(aoi, zoom, date_from=None, date_to=None, min_coverage=0.0, include_geojson=False, fallback_levels=0, source="google") -> dict` | Discover AOI capture dates & `coverage_ratio`. |
| `client.query_catalog(features, zoom, source="google", date_from=None, date_to=None, min_coverage=0.0, provider_include=None, provider_exclude=None, fallback_levels=0, max_tiles=None, force_no_limit=False, id_field=None, out_csv=None, out_matrix=None) -> dict` | Joint BFS catalog across many features; optionally writes `catalog.csv` & Year × Feature matrix CSV. |
| `client.compile_selection(catalog_or_features, rules, zoom=None, out_dir=".", features=None, ...) -> list[BatchTaskSpec]` | Compile declarative `SelectionRuleSpec` rules (`yearly`, `date_window`, `exact_dates`, `latest_n`) into batch tasks. |
| `client.compile_from_catalog_csv(csv_path, features, zoom=None, out_dir=".", ...) -> list[BatchTaskSpec]` | Compile human-edited `catalog.csv` (`select==1`) into batch tasks (preserving per-row `source`). |
| `client.plan(aoi, zoom, date=None, match_policy="on_or_before", fallback_levels=0, max_tiles=None, max_date_diff_days=None, force_no_limit=False, source="google") -> dict` | Dry-run tile plan for Google Earth or Esri Wayback (zero imagery HTTP requests). |
| `client.download_geotiff(aoi, zoom, date, out_path, ..., source="google", pack="tif", overviews=False, cog=False, max_raster_mb=None, compression="jpeg_passthrough", alpha=False, clip_aoi=False, target_crs=None, preview_png=None, provenance_json=None, stac_json=None, world_file=False, overwrite=False, progress_cb=None) -> dict` | Export GeoTIFF (Google `EPSG:4326` or Wayback `EPSG:3857`; default `jpeg_passthrough` with auto-`deflate` fallback; streaming pure-Rust `overviews`/`cog`), GPKG, or MBTiles + optional preview PNG, provenance JSON, and STAC 1.0.0 Item (`stac_json=True` or custom path). |
| `client.download_batch(tasks, job_dir=None, resume=False, retry_only_retryable=False, pack="tif", overviews=False, cog=False, max_active_tasks=16, max_ram_mb=512, progress_cb=None) -> list[dict]` | Batch scheduler with `JobLedger` & `resume`. For `pack="tif"`, inspects each task's `source` (`"google"` / `"wayback"`) and routes mixed dual-source batches to the Google sliding-window engine and deduplicated concurrent Wayback runner while preserving original task order. |
| `gehi.export_stac(reports, out_dir, collection_id="gehi-collection", title=None, description=None, overwrite=False) -> dict` | Export a STAC 1.0.0 Collection (`collection.json` + per-item `.stac.json`) from Google and/or Wayback `download_geotiff` / `download_batch` report dicts (offline, no `Client` required). |

## Tier 2 — Mid-Level Data & Tile Streaming API

| Method | Purpose |
| :--- | :--- |
| `client.resolve_tiles(aoi, zoom, date=None, match_policy="on_or_before", fallback_levels=0, max_tiles=None, max_date_diff_days=None) -> list[TilePlanDict]` | Resolve per-tile metadata plans without fetching imagery. |
| `client.fetch_tiles(plans, decode=False) -> list[FetchedTileDict]` | Concurrently fetch resolved plans (`jpeg` bytes; `array` uint8 if `decode=True`). |
| `client.read_array(aoi, zoom, date=None, ..., alpha=False, clip_aoi=False, resample_mode="nearest", max_raster_mb=None, source="google") -> tuple[NDArray[np.uint8], RasterMetaDict]` | Return stitched `(H, W, C)` NumPy array + `RasterMetaDict` (`EPSG:4326` for Google, `EPSG:3857` for Wayback) without writing to disk. |
| `client.render_xyz_tile(date, z, x, y, match_policy="on_or_before", fallback_levels=0, ..., lock_zoom=None, zoom_offset=0, default_fallback=None, default_layer_only=False, provider_include=None, provider_exclude=None, tile_size=256, output_format="png", jpeg_quality=88, source="google") -> tuple[NDArray[np.uint8], bytes, XyzTileMetaDict]` | Render Web Mercator `256x256` or `512x512` tile (`png` / `jpg` / `auto`, Google or Wayback) with TurboJPEG SIMD encoding. |
| `client.identify_point(lon, lat, zoom, date=None, match_policy="on_or_before", fallback_levels=6, ..., lock_zoom=None, default_fallback=None, source="google") -> dict` | Zero-imagery-HTTP point tile identify (actual date, provider/copyright, tile bounds, available dates; Wayback enriches real satellite capture date, sensor & resolution via `metadataLayerUrl`). |
| `client.inspect_viewport(aoi, zoom, date=None, match_policy="on_or_before", fallback_levels=6, ..., max_tiles=None, source="google") -> dict` | Zero-imagery-HTTP viewport QA grid reporting per-tile dates, fallback depth, and coverage. |
| `client.render_point_patch(lon, lat, zoom, size=256, date=None, ..., output_format="auto", jpeg_quality=88, source="google") -> tuple[bytes, dict]` | Render centered `size × size` point crop (ideal for multi-temporal filmstrips or ML patches). |
| `client.dump_tiles(aoi, zoom, date, out_dir, ..., write_manifest=True, format_template=None, source="google", progress_cb=None) -> dict` | Dump raw Google Keyhole or Esri Wayback JPEG tiles + `manifest.json`. |
| `client.dbroot_info(force_refresh=False) -> dict` / `client.provider_copyright(provider_id) -> str \| None` | Inspect `dbRoot.v5` metadata and provider attributions. |

## Tier 3 — Low-Level Protocol, Telemetry & Offline Math

- **Offline module functions (no `Client`, no network)**: `gehi.lonlat_to_tile(lon, lat, level)`, `gehi.tile_from_path(path)`, `gehi.tile_from_row_col(row, col, level)`, `gehi.aoi_to_tiles(aoi, zoom)`, `gehi.tiles_to_packet_prefixes(paths)`, `gehi.read_features(path, id_field=None)`, `gehi.features_from_geodataframe(gdf, id_field=None)`, `gehi.export_stac(reports, out_dir, ...)`.
- **Low-level client methods**: `client.get_packet(prefix, epoch)`, `client.fetch_raw_tile(path, epoch, date=None, is_default_layer=False) -> bytes`, `client.metrics()`, `client.cache_stats()`, `client.cache_prune(max_bytes)`, `client.cache_clear(scope="all")` (`"all"|"dbroot"|"packets"|"tiles"|"negative"`), `client.flush()`.

## Exceptions & End-to-End Dual-Source Pattern

Base class `gehi.GehiError` exposes `.code`, `.retryable`, `.hint`, `.message`, `.details`. Subclasses: `InvalidInputError`, `NoDataError`, `BudgetExceededError`, `RateLimitedError`, `NetworkError`, `ProtocolError`, `IoError`, `CancelledError`.

```python
import gehi

features = gehi.read_features("plots.gpkg", id_field="plot_id")
with gehi.Client(cache_mode="meta", proxy_file="proxies.toml") as client:
    catalog = client.query_catalog(
        features, zoom=17, source="all", min_coverage=0.85,
        out_csv="catalog.csv", out_matrix="coverage_matrix.csv",
    )
    tasks = client.compile_selection(
        catalog,
        rules=[{
            "kind": "latest_n",
            "n": 2,
            "min_coverage": 0.85,
        }],
        out_dir="out/tifs", features=features,
    )
    results = client.download_batch(tasks, job_dir="job_ledger", pack="tif", overviews=True)
    ok_reports = [r["report"] for r in results if r.get("report") and not r.get("error")]
    gehi.export_stac(ok_reports, "out/stac", collection_id="plots-v1", overwrite=True)
```
