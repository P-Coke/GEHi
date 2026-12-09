---
name: gehi
description: Discover, catalog, plan, and download Google Earth & Esri Wayback Historical Imagery (GEHi v0.2) via the `gehi` CLI or Python SDK. Activate for historical satellite imagery, multi-feature catalogs, or GeoTIFF/GPKG/MBTiles exports.
---

# GEHi Skill (v0.2)

**Contract**: `gehi` emits a single JSON envelope (`{"ok","schema_version":"1","command","data","warnings","error","telemetry"}`) on **stdout**; progress and logs go to **stderr**.

## Core Workflow ("查片 → 挑片 → 下片")

- **Diagnose (`gehi doctor`)**: Check `dbRoot.v5`, egresses, cache, and GDAL before retrying failures.
- **Discover (`gehi dates` / `gehi catalog`)**: Query `--point`/`--bbox`/`--aoi`/`--wkt` (`.geojson|.shp|.gpkg|.kml|.kmz|.wkt`, auto-WGS84, `--id-field`); for multi-feature jobs use `gehi catalog --out-csv --out-matrix` with `--source google|wayback|all`.
- **Plan (`gehi plan`)**: Dry-run quadtree metadata (zero imagery HTTP requests); inspect `resolved_tiles`, `exact_date_ratio`, `actual_dates`, and `estimated_bytes`.
- **Download (`gehi download` / `gehi batch`)**: Export GeoTIFF (default `--compression jpeg-passthrough`, auto-falls back to `deflate` when `--alpha`/`--clip-aoi`/`--crs`/`--fallback-levels`/`--preview-png` is set; `--overviews`/`--cog`) or lossless `--pack gpkg|mbtiles`; `gehi batch` uses continuous sliding-window scheduling (`--job-dir`/`--resume`) for 100+ polygons.
- **Utilities (`gehi dump` / `gehi cache`)**: Dump raw Keyhole JPEGs or manage local caches (`stats|prune|clear`).
- **Verify**: Check `exact_date_ratio`, `actual_dates`, `missing_tiles`, `fallback_zoom_tiles`, and `--preview-png`.

## Non-Negotiable Guardrails

- **Coordinates & dates**: Always `lon,lat` / `west,south,east,north` (`EPSG:4326`), ISO `YYYY-MM-DD` or `latest`.
- **Date honesty**: Default `--match on_or_before` fills tiles `<= --date`; never claim exact date when `exact_date_ratio < 1.0`.
- **Sources**: `--source google|wayback|all` for `dates`/`catalog`/`plan`; `download`/`batch` require concrete `google` or `wayback`.
- **Budgets & RAM**: Obey `--max-tiles 5000` (never pass `0` blindly; use `error.details.recommended_zoom` on exit `4`) and `--max-raster-mb 512`.
- **Disk & overwrite**: Keep default `--cache meta` (zero `tiles.sqlite` unless `--cache full`) and `--overwrite` off unless replacing intentionally.

## References (Read On Demand)

- `references/recipes.md` — CLI templates (`doctor`, `dates`, `catalog`, `plan`, `download`, `batch`, `dump`, `cache`), `--proxy-file`, `--spec`, and global flags.
- `references/troubleshooting.md` — Exit codes (`0/2/3/4/5/6/7/130`), `GEHI_*` recovery, `doctor`, multi-proxy, ledger `--resume`, and cache hygiene.
- `references/python-api.md` — 3-tier `gehi` Python SDK (`read_features`, `features_from_geodataframe`, `query_catalog`, `download_batch`).
