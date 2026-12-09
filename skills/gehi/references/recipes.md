# GEHi v0.2 CLI Recipes

All commands accept global flags before or after the subcommand. AOI subcommands require **exactly one** of `--bbox W,S,E,N`, `--aoi <FILE>`, or `--wkt "<WKT>"`.

**Vector inputs (`--aoi`)**: `.geojson`, `.shp`, `.gpkg`, `.kml`, `.kmz`, `.wkt` — automatically reprojected to `EPSG:4326` (WGS84). Use `--id-field <COL>` to map a vector attribute to `feature_id` for multi-feature splitting.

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

- `catalog.csv` columns: `feature_id,source,date,year,month,provider_id,provider_name,coverage_ratio,exact_tiles,total_tiles,zoom,select`. Edit `select` to `1` for rows you want to download, then pass to `gehi batch --tasks ./catalog.csv --aoi ./plots.shp --id-field plot_id -o ./out/`.
- `coverage_matrix.csv`: rows = `feature_id`, columns = sorted years, cells = `YYYY-MM-DD (cov%)`.

## 4. `plan` — Dry-Run Budget & Date-Fidelity Check

```bash
# Zero imagery HTTP requests; match policies: exact | on_or_before | closest | on_or_after
gehi plan --bbox 116.385,39.900,116.400,39.915 -z 17 \
  --source google --date 2020-05-01 --match on_or_before --fallback-levels 1 --max-tiles 5000

# Strict single-date check within ±30 days on Esri Wayback (native EPSG:3857, zoom 0..=23)
gehi plan --aoi ./aoi.kml -z 17 --source wayback --date 2020-05-01 --match closest --max-date-diff-days 30
```

## 5. `download` — GeoTIFF, COG/Overviews, GPKG/MBTiles & Multi-Date Stack

```bash
# Single GeoTIFF with pure-Rust tiled overviews or COG (--cog uses gdal_translate -of COG with pure-Rust fallback)
gehi download --bbox 116.385,39.900,116.400,39.915 -z 17 \
  --source google --date 2020-05-01 --match on_or_before --fallback-levels 1 \
  --compression deflate --overviews --provenance --preview-png ./out/preview.png \
  --max-raster-mb 512 -o ./out/aoi_2020_z17.tif

# Multi-date time-series packaged losslessly into ONE GeoPackage or MBTiles (zero JPEG re-encode)
gehi download --aoi ./aoi.gpkg -z 17 --source google \
  --date 2016-06-01,2020-06-01,2024-06-01 --pack gpkg -o ./out/aoi_stack.gpkg

# Esri Wayback native EPSG:3857 COG export
gehi download --aoi ./aoi.geojson -z 17 --source wayback --date 2022-06-01 \
  --cog --alpha --clip-aoi -o ./out/aoi_wayback_2022.tif
```

Other download flags: `--pack <tif|gpkg|mbtiles>`, `--compression <jpeg-passthrough|deflate|zstd|lzw|jpeg|none>` (default `jpeg-passthrough`: snaps to 256px tile bounds with zero decode/re-encode, and automatically falls back to `deflate` when `--alpha`, `--clip-aoi`, `--crs`, `--fallback-levels`, or `--preview-png` is active), `--jpeg-quality` (`90`), `--alpha`/`--no-alpha` (CLI default 3-band RGB), `--crs <EPSG:...>`, `--resample <nearest|bilinear>`, `--bigtiff <auto|yes|no>`, `--world-file`, `--preview-max-edge` (`1024`), `--max-date-diff-days`, `--max-tiles` (`5000`), `--overwrite`.

## 6. `batch` — Global Flattened Batch Scheduler ("下片")

Schedules 100+ small polygons across multiple dates using a continuous sliding window with max-overlap greedy admission (`--max-active-tasks 16`, `--max-ram-mb 512`), global tile deduplication, persistent job ledger (`job_state.jsonl`, `failed_tasks.jsonl`, `failed_tasks.csv`), and `--resume`.

```bash
# Mode A: From human-edited catalog.csv (rows with select==1), packed per-feature into <feature_id>.gpkg
gehi --proxy-file ./proxies.txt batch \
  --manifest ./catalog.csv --aoi ./plots.shp --id-field plot_id \
  --source google --pack gpkg --out-dir ./out/gpkg/ --job-dir ./job_ledger/

# Mode B: Declarative SelectionRule JSON (--spec)
gehi batch --aoi ./plots.gpkg --id-field plot_id --spec ./rules.json -z 17 \
  --source google --cog --out-dir ./out/tifs/ --job-dir ./job_ledger/

# Mode C: Heterogeneous JSONL manifest
gehi batch --tasks ./tasks.jsonl --max-tiles 5000 --job-dir ./job_ledger/

# Resume an interrupted or partially failed batch job (pass original manifest/spec + --resume)
gehi batch --manifest ./catalog.csv --aoi ./plots.shp --id-field plot_id \
  --out-dir ./out/gpkg/ --resume ./job_ledger/ --retry-only-retryable
```

**Declarative `--spec` (`rules.json`) example** (`kind`: `yearly` | `date_window` | `exact_dates`; `pick`: `best_coverage` | `latest` | `all` | `{"closest_to":"YYYY-MM-DD"}`):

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
  }
]
```

**JSONL `tasks.jsonl` line example** (`bbox` string or `[w,s,e,n]`, `aoi`, or `wkt`; `zoom`, `output` required):

```json
{"id":"site1","bbox":"116.385,39.900,116.400,39.915","zoom":17,"date":"2020-05-01","match":"on_or_before","fallback_levels":1,"provenance":true,"output":"./out/site1.tif"}
```

## 7. `dump` — Raw Validated Keyhole JPEG Tiles

```bash
# Default template: {z}/{col}/{row}.jpg; placeholders: {z},{col},{row},{path},{date},{epoch},{provider}
gehi dump --bbox 116.385,39.900,116.400,39.915 -z 17 --date 2020-05-01 \
  --match on_or_before --fallback-levels 1 \
  --format-template "{z}/{date}_{col}_{row}.jpg" -o ./out/tiles/
# Pass --no-manifest to skip manifest.json
```

## 8. `cache` — Inspect, Prune & Clear

```bash
gehi cache stats
gehi cache prune --max-gb 2.0
gehi cache clear --scope meta       # scopes: all | meta | tiles | dbroot | packets | negative
```
