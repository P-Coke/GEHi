# GEHi v1.2 CLI Recipes

All commands accept global flags before or after the subcommand. AOI subcommands require **exactly one** of `--bbox W,S,E,N`, `--aoi <FILE>`, or `--wkt "<WKT>"`.

**Vector inputs (`--aoi`)**: `.geojson`, `.shp`, `.gpkg`, `.kml`, `.kmz`, `.wkt` — automatically reprojected to `EPSG:4326` (WGS84). Use `--id-field <COL>` to map a vector attribute to `feature_id` for multi-feature splitting.

**Zoom ↔ Ground Resolution (GSD)** (`156543 * cos(lat) / 2^z` m/px; multiply equator value by `cos(lat)`, e.g. `~0.77` at 40°N):
- `z=15`: ~4.8 m (3.7 m @ 40°N) | `z=16`: ~2.4 m (1.8 m @ 40°N) | `z=17`: ~1.2 m (0.9 m @ 40°N) | `z=18`: ~0.6 m (0.46 m @ 40°N) | `z=19`: ~0.3 m (0.23 m @ 40°N).

**Choosing `--source`**:
- `google`: Deepest historical archive (2000s+), native `EPSG:4326`, exact acquisition dates.
- `wayback`: Esri World Imagery Wayback (2014+), native `EPSG:3857`, uniform color balance, strong fallback for cloudy/sparse Google periods (release date ≠ real capture date; use `identify` for `SRC_DATE`).
- `all`: Joint discovery in `dates` / `catalog` / `gehi serve`, and mixed-source GeoTIFF export in `batch --pack tif`.

## Global Flags

| Flag | Env | Default | Purpose |
| :--- | :--- | :--- | :--- |
| `--proxy <URL>` | `GEHI_PROXIES` | system proxy | HTTP/HTTPS/SOCKS5 proxy (repeatable or comma-separated) |
| `--proxy-file <FILE>` | — | — | Multi-proxy pool config (`.txt`, `.json`, or `.toml`) |
| `--include-direct` | — | `false` | Prepend a direct (non-proxied) egress slot alongside configured proxies |
| `--no-proxy` | — | `false` | Direct mode; ignores system proxy, `--proxy`, and `--proxy-file` |
| `--cache <meta\|full\|off>` | — | `meta` | `meta` (`meta.sqlite` + BBR warm-start only, zero `tiles.sqlite`), `full` (+ `tiles.sqlite`), `off` (RAM L1 only) |
| `--cache-dir <DIR>` | `GEHI_CACHE_DIR` | platform cache | Persistent SQLite cache directory |
| `--max-cache-gb <F64>` | `GEHI_MAX_CACHE_GB` | `10.0` | `tiles.sqlite` cap in GiB (`full` mode) |
| `--connections <1..=16>` | — | `8` | Persistent HTTP/2 connections per egress |
| `--min-concurrency <N>` / `--max-concurrency <N>` | — | `16` / `512` | Per-egress BBR/AIMD concurrency bounds (initial `48`; cross-session warm-start + Goodput-RTT joint routing) |
| `--timeout-secs <SECS>` | — | `30` | Per-request HTTP timeout |
| `--format <json\|text>` / `--json` | — | `json` | stdout format (`--json` forces JSON envelope) |
| `--progress <none\|jsonl\|bar>` | — | TTY=`bar`, pipe=`none` | stderr progress reporting |

**`--proxy-file` formats** (plain-text, JSON, or TOML):

```text
# proxies.txt (one URL per line; "direct" enables include_direct)
http://127.0.0.1:10808
http://127.0.0.1:10809
```

```toml
# proxies.toml
include_direct = false
[[egresses]]
name = "proxy-1"
proxy_url = "http://127.0.0.1:10808"
connections = 8
max_concurrency = 256
```

## 1. `doctor` — Connectivity, Egresses, Cache & GDAL Check

```bash
gehi doctor
gehi --proxy http://127.0.0.1:10808 --proxy http://127.0.0.1:10809 doctor
gehi --proxy-file ./proxies.toml --include-direct doctor
gehi --no-proxy doctor
```

## 2. `dates` — Historical Date Discovery (Google Earth & Esri Wayback)

```bash
# AOI coverage discovery (-z required for AOI; --source google|wayback|all)
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 \
  --source all --from 2015-01-01 --to 2024-12-31 --min-coverage 0.8

# Point discovery (default zoom range 14..=19; cannot combine -z with --min-zoom/--max-zoom)
gehi dates --point 116.391,39.907 --min-zoom 15 --max-zoom 19 --source wayback

# Multi-format vector AOI + GeoJSON footprint export
gehi dates --aoi ./sites.gpkg --id-field site_id -z 16 --fallback-levels 1 --out-geojson ./dates.geojson
```

## 3. `catalog` — Multi-Feature Catalog ("查片 → 挑片")

Runs ONE joint BFS `qp-*` pass across all features, outputting a selectable `catalog.csv` (`select` column = `0`/`1`) and a `Year × Feature` coverage matrix CSV.

```bash
gehi catalog --aoi ./plots.shp --id-field plot_id -z 17 \
  --source all --from 2015-01-01 --to 2025-12-31 --min-coverage 0.8 \
  --provider-include "Maxar|Airbus" --provider-exclude "Landsat" \
  --max-tiles 5000 --out-csv ./catalog.csv --out-matrix ./coverage_matrix.csv
```

- `catalog.csv` columns: `feature_id,source,date,year,month,provider_id,provider_name,coverage_ratio,exact_tiles,total_tiles,zoom,select`. Edit `select` to `1` for rows you want to download, then pass to `gehi batch --manifest ./catalog.csv --aoi ./plots.shp --id-field plot_id --source all --pack tif --out-dir ./out/`.
- `coverage_matrix.csv`: rows = `feature_id`, columns = sorted years, cells = `YYYY-MM-DD (cov%)`.

## 4. `plan` — Dry-Run Budget & Date-Fidelity Check

```bash
# Zero imagery HTTP requests; match policies: exact | on_or_before | closest | on_or_after
gehi plan --bbox 116.385,39.900,116.400,39.915 -z 17 \
  --source google --date 2020-05-01 --match on_or_before --fallback-levels 1 --max-tiles 5000

# Strict single-date check within ±30 days on Esri Wayback (native EPSG:3857, zoom 0..=23)
gehi plan --aoi ./aoi.kml -z 17 --source wayback --date 2020-05-01 --match closest --max-date-diff-days 30
```

## 5. `download` — GeoTIFF, COG/Overviews, STAC 1.0.0, GPKG/MBTiles & Multi-Date Stack

```bash
# Single GeoTIFF with streaming pure-Rust tiled overviews (or --cog) and STAC 1.0.0 Item sidecar
gehi download --bbox 116.385,39.900,116.400,39.915 -z 17 \
  --source google --date 2020-05-01 --match on_or_before --fallback-levels 1 \
  --compression deflate --overviews --provenance --stac --preview-png ./out/preview.png \
  --max-raster-mb 512 -o ./out/aoi_2020_z17.tif

# Multi-date time-series packaged losslessly into ONE GeoPackage or MBTiles (zero JPEG re-encode)
gehi download --aoi ./aoi.gpkg -z 17 --source google \
  --date 2016-06-01,2020-06-01,2024-06-01 --pack gpkg -o ./out/aoi_stack.gpkg

# Esri Wayback native EPSG:3857 GeoTIFF (supports jpeg-passthrough, sidecars, --crs, --overviews/--cog, --stac)
gehi download --aoi ./aoi.geojson -z 17 --source wayback --date 2022-06-01 \
  --world-file --provenance --stac --cog -o ./out/aoi_wayback_2022.tif
```

Other download flags:
- `--pack <tif|gpkg|mbtiles>`, `--compression <jpeg-passthrough|deflate|zstd|lzw|jpeg|none>` (default `jpeg-passthrough` for both Google & Wayback: snaps to 256px tile bounds with zero decode/re-encode, and automatically falls back to `deflate` when `--alpha`, `--clip-aoi`, `--crs`, `--fallback-levels`, or `--preview-png` is active).
- Every GeoTIFF report exposes `effective_compression` and `grid_snapped_to_tiles` so callers know whether passthrough or decoded compression was used and whether output bounds were tile-snapped.
- `--stac` writes a STAC 1.0.0 Item sidecar (`<output>.stac.json`, or `<out_dir>/collection.json` for multi-date stacks) with upfront `--overwrite` protection.
- `--jpeg-quality` (`90`), `--alpha`/`--no-alpha` (CLI default 3-band RGB), `--crs <EPSG:...>`, `--resample <nearest|bilinear>`, `--bigtiff <auto|yes|no>`, `--world-file`, `--preview-max-edge` (`1024`), `--max-date-diff-days`, `--max-tiles` (`5000`), `--overwrite`.

## 6. `batch` — Global Flattened Batch Scheduler ("下片")

Schedules 100+ small polygons across multiple dates using a continuous sliding window with max-overlap greedy admission (`--max-active-tasks 16`, `--max-ram-mb 512`), global tile deduplication, persistent job ledger (`job_state.jsonl`, `failed_tasks.jsonl`, `failed_tasks.csv`), `--resume`, and optional `--out-stac <DIR>` STAC 1.0.0 Collection export.

For `--pack tif`, `gehi batch --source all` (and mixed-source `catalog.csv` / JSONL manifests) automatically routes each task by its `source` (`google` / `wayback`) into the Google sliding-window scheduler and the deduplicated concurrent Wayback batch runner while preserving original task ordering and a single unified ledger + STAC Collection. (`--pack gpkg|mbtiles` requires a single homogeneous `--source google|wayback`.)

```bash
# Mode A: From human-edited catalog.csv (rows with select==1), packed per-feature into <feature_id>.gpkg
gehi --proxy-file ./proxies.txt batch \
  --manifest ./catalog.csv --aoi ./plots.shp --id-field plot_id \
  --source google --pack gpkg --out-dir ./out/gpkg/ --job-dir ./job_ledger/

# Mode B: Mixed dual-source (--source all) declarative SelectionRule JSON (--spec) + STAC Collection
gehi batch --aoi ./plots.gpkg --id-field plot_id --spec ./rules.json -z 17 \
  --source all --pack tif --cog --out-dir ./out/tifs/ --job-dir ./job_ledger/ --out-stac ./out/stac/

# Mode C: Heterogeneous JSONL manifest (per-line "source": "google" | "wayback")
gehi batch --tasks ./tasks.jsonl --source all --max-tiles 5000 --job-dir ./job_ledger/

# Resume an interrupted or partially failed batch job (pass original manifest/spec + --resume)
gehi batch --manifest ./catalog.csv --aoi ./plots.shp --id-field plot_id \
  --source all --out-dir ./out/tifs/ --resume ./job_ledger/ --retry-only-retryable
```

**Declarative `--spec` (`rules.json`) examples** (ready-to-use validated templates live in `assets/rules_yearly.json` and `assets/rules_latest_n.json`; `kind`: `yearly` | `date_window` | `exact_dates` | `latest_n`; `pick`: `best_coverage` | `latest` | `all` | `{"closest_to":"YYYY-MM-DD"}`; pass `--source all` on `gehi batch` for dual-source Google + Wayback compilation):

```json
[
  {
    "feature_id": null,
    "rule": {
      "kind": "yearly",
      "from_year": 2018,
      "to_year": 2024,
      "season_from": [6, 1],
      "season_to": [9, 30],
      "pick": "best_coverage",
      "min_coverage": 0.9
    }
  },
  {
    "feature_id": "priority_plot",
    "rule": {
      "kind": "latest_n",
      "n": 3,
      "min_coverage": 0.85
    }
  }
]
```

**JSONL `tasks.jsonl` line example** (`bbox` string or `[w,s,e,n]`, `aoi`, or `wkt`; `zoom`, `output` required; optional `source`: `"google" | "wayback"`):

```json
{"id":"site1","source":"google","bbox":"116.385,39.900,116.400,39.915","zoom":17,"date":"2020-05-01","match":"on_or_before","fallback_levels":1,"provenance":true,"output":"./out/site1.tif"}
```

## 7. `dump` — Raw Validated JPEG Tiles (Google Earth & Esri Wayback)

```bash
# Google Earth Keyhole tiles (default template: {z}/{col}/{row}.jpg; placeholders: {z},{col},{row},{path},{date},{epoch},{provider})
gehi dump --bbox 116.385,39.900,116.400,39.915 -z 17 --source google --date 2020-05-01 \
  --match on_or_before --fallback-levels 1 \
  --format-template "{z}/{date}_{col}_{row}.jpg" -o ./out/tiles/

# Esri Wayback Web Mercator tiles (default template: {z}/{x}/{y}.jpg; placeholders: {z},{x},{y},{date},{release})
gehi dump --bbox 116.385,39.900,116.400,39.915 -z 17 --source wayback --date 2022-06-01 \
  --format-template "{release}/{z}_{x}_{y}.jpg" -o ./out/wb_tiles/
# Pass --no-manifest to skip manifest.json
```

## 8. `cache` — Inspect, Prune & Clear

```bash
gehi cache stats
gehi cache prune --max-gb 2.0
gehi cache clear --scope meta       # scopes: all | meta | tiles | dbroot | packets | negative
```

- **Esri Wayback fast query & streaming download**: AOI discovery (`dates` / `catalog`) uses 2D bundle-aligned `tilemap` block probing (real viewport `coverage_ratio` + automatic 1×1 fallback), whole-tile change caching, and empty-zoom pruning; GeoTIFF downloads use uncapped AIMD/BBR cross-row sliding-window streaming with cross-release JPEG cache deduplication.

## 9. `serve` — Local XYZ / WMTS Tile & Control-Plane Server (QGIS 3.40–4.0+ Plugin)

Starts a high-performance local HTTP/1.1 server (`--cache full` default 2 GiB disk cache, `--connections 2`, `--min-concurrency 8`, initial `48`, `--l1-rendered-mb 256`, `--l1-decoded-mb 96`, `--tile-quality 88`, TurboJPEG SIMD, Single-Flight L1, Center-First `PriorityGate`, and background prewarm for both Google Keyhole & `wayback.maptiles.arcgis.com`), prints a single-line JSON readiness handshake on `stdout`, and serves until Ctrl+C (or stdin EOF with `--watch-stdin`).

```bash
# Default loopback binding with auto-generated 32-char auth token and ephemeral port (used by qgis/gehi_qgis/)
gehi serve --port 0 --watch-stdin

# Local manual QGIS testing on fixed port without token auth (loopback-only unless --allow-insecure-remote)
gehi serve --host 127.0.0.1 --port 8765 --no-auth
```

Key endpoints:
- **XYZ tiles**: `GET /tiles/{google|google_default|wayback}/{latest|YYYY-MM-DD|r<num>}/{z}/{x}/{y}.{auto|jpg|png}?tile_size=256|512&policy=on_or_before&fallback=6&lock_zoom=&default_fallback=`
- **WMTS 1.0.0** (recommended for QGIS 96 DPI 512px tiles): `GET /wmts/{source}/{date}/WMTSCapabilities.xml` (`GoogleMapsCompatible512` & `GoogleMapsCompatible`)
- **Interactive metadata & dual-source discovery**:
  - `GET /api/dates?bbox=...&z=...&source=google|wayback|all` (unilateral fault tolerance when `source=all`; real Wayback `coverage_ratio`)
  - `GET /api/point-dates?lon=...&lat=...&source=google|wayback|all&min_zoom=10&max_zoom=20&fallback=0` (cross-zoom point history with per-record `source`, `tile_id`, `tile_bounds`, and `gsd_m`)
  - `GET /api/identify` (Google tile provenance + Esri Wayback real capture date `SRC_DATE`, sensor/provider `NICE_DESC`/`NICE_NAME`, `SRC_RES`, `SRC_ACC` via `metadataLayerUrl`)
  - `GET /api/qa-grid`, `GET /api/filmstrip/tile`, `POST /api/viewport`, `POST /api/prefetch`
- **Async jobs & admin** (`32 MiB` body limit on `/api/plan` & `/api/jobs/*`; supports `stac_json` & preserves `compression` in COG/overviews): `POST /api/plan`, `POST /api/jobs/{download|catalog|batch}`, `GET /api/jobs/{id}`, `GET /api/jobs/{id}/events` (SSE with Lagged terminal recovery), `DELETE /api/jobs/{id}`, `GET /api/health`, `GET /api/metrics`, `POST /api/config`, `POST /api/cache/clear`
