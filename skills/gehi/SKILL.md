---
name: gehi
description: >-
  Query and download Google Earth & Esri Wayback historical satellite imagery
  (GeoTIFF/COG/GPKG/MBTiles/STAC) via GEHi CLI, Python SDK, or local QGIS WMTS
  server. Use for historical imagery, 谷歌地球历史卫星影像, Wayback, QGIS WMTS,
  or multi-polygon batches. Do NOT use for Sentinel-2, Landsat, MODIS, DEM, or
  OSM vector downloads.
license: MIT
compatibility: CLI-first (`gehi` binary via scripts/ensure_gehi.py); Python wheel on demand.
metadata:
  author: P-Coke
  version: "1.1"
  repository: https://github.com/P-Coke/GEHi
---

# GEHi Skill

JSON stdout (`ok/data/error/telemetry`); progress on stderr.

## 0. Preflight
- Inspect: `python scripts/ensure_gehi.py`
- Missing CLI: `python scripts/ensure_gehi.py --install cli` (use `cli.path` if `cli.in_path` is `false`).
- Python script needed: `python scripts/ensure_gehi.py --install python`

## 1. Route by Task (Read ONLY needed file)
| Intent | Action / File |
| :--- | :--- |
| Check dates | `gehi dates --source all`; `references/recipes.md` |
| Single-AOI download / COG / GPKG / STAC | `gehi plan` → `gehi download`; `references/recipes.md` |
| Multi-polygon / multi-year batch | `gehi catalog` → `scripts/summarize_catalog.py` → `gehi batch`; `assets/` |
| Local XYZ/WMTS server & QGIS plugin | `gehi serve` (`qgis/gehi_qgis/`); `references/recipes.md` |
| NumPy / GeoPandas / Python SDK (`identify_point`, `render_point_patch`) | `references/python-api.md` |
| Checkpoints, source choice & QC | `references/workflow.md` |
| Non-zero exit (`2/3/4/5/6/7/130`) | `references/troubleshooting.md` |

## 2. Hard Guardrails
- Strictly `lon,lat` / `west,south,east,north` (`EPSG:4326`) and ISO `YYYY-MM-DD`.
- Never claim exact date if `exact_date_ratio < 1.0` or `fallback_zoom_tiles > 0`.
- Obey `--max-tiles 5000`; on exit `4`, report `recommended_zoom` and ask first.
- Keep `--cache meta`; never pass `--overwrite` silently on exit `7`.
- Run `gehi doctor` before retries on exit `5`/`6`.
