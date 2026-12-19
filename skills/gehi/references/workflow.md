# GEHi Agent Workflow, Checkpoints & Delivery QC

Read this guide only for multi-step orchestration, ambiguous user requests, or quality verification.

## 1. Runtime & Interface Selection (CLI-First, Python-On-Demand)

| Scenario | Recommended Runtime | Why |
| :--- | :--- | :--- |
| Date discovery, single/multi-date downloads, COG/STAC, GPKG/MBTiles, 100+ polygon batches | **`gehi` CLI** (`scripts/ensure_gehi.py --install cli`) | Zero Python env pollution; deterministic JSON envelope & exit codes (`0/2/3/4/5/6/7/130`). |
| Interactive desktop timeline, dual-source (`Google + Esri`) browsing & Tile Identify in QGIS 3.40–4.0+ | **`gehi serve` + QGIS Plugin** (`qgis/gehi_qgis/`) | Native WMTS 512px, dual-source timeline, click-to-identify with real Wayback capture dates & multi-zoom tree. |
| In-memory NumPy arrays (`read_array`), GeoPandas `GeoDataFrame`, `identify_point` / `render_point_patch`, PyTorch/ML pipelines | **Python SDK** (`scripts/ensure_gehi.py --install python`) | Zero-copy `(H, W, C)` uint8 NumPy arrays, shared Google/Wayback cache pool, and interactive helpers. |
| GitHub Releases unreachable/blocked on host, but PyPI mirror works | **Python SDK fallback** (`pip install gehi`) | Allows full execution via Python SDK without downloading GitHub binaries. |

## 2. Standard 4-Stage Execution Loop

1. **Preflight & Diagnose**:
   - Run `python scripts/ensure_gehi.py`. If `cli.installed == false`, run `python scripts/ensure_gehi.py --install cli`.
   - If `cli.in_path == false`, invoke the absolute `cli.path` returned in JSON directly in the current shell.
   - Before the first network job (or after any exit `5`/`6`), run `gehi doctor` to verify proxy connectivity, `dbRoot.v5`, and optional `gdalwarp`.
2. **Discover & Summarize (Token-Safe)**:
   - For single point/AOI: `gehi dates --source all ...` → pipe to `python scripts/summarize_catalog.py -` when output is large.
   - For vector files with multiple features: `gehi catalog --aoi <FILE> --id-field <COL> --source all --out-csv catalog.csv --out-matrix coverage_matrix.csv` → summarize with `python scripts/summarize_catalog.py catalog.csv`.
3. **Plan Before Heavy Downloads**:
   - Always run `gehi plan` (zero imagery HTTP requests) before downloading large or high-zoom AOIs to verify `total_tiles`, `estimated_bytes`, `exact_date_ratio`, and `actual_dates`.
4. **Download / Batch**:
   - Single AOI: `gehi download` (add `--stac` for STAC 1.0.0 Item, `--cog` / `--overviews` for pyramids, `--pack gpkg` for multi-date QGIS archive).
   - Multi-feature / multi-year: `gehi batch --source all --pack tif --job-dir ./job_ledger --out-stac ./stac` (or `--pack gpkg` with a single concrete `--source google|wayback`).
   - Prefer ready-made validated templates in `assets/` (`rules_yearly.json`, `rules_latest_n.json`, `tasks.jsonl`, `proxies.toml`) instead of authoring JSON/TOML from memory.

## 3. Mandatory Human-in-the-Loop Checkpoints

Pause and ask the user before proceeding whenever any of the following occurs:

- **Ambiguous Location**: User gave only a place name without coordinates or vector file → confirm exact `west,south,east,north` (`EPSG:4326`) before downloading.
- **Budget Exceeded (Exit `4` / `GEHI_BUDGET_EXCEEDED`)**: Present `estimated_tiles`, `max_tiles`, and `recommended_zoom` from `error.details`. Never silently pass `--max-tiles 0`.
- **Degraded Date Fidelity**: `exact_date_ratio < 0.8` or `fallback_zoom_tiles > 0` → report actual tile dates and ask whether to pick another date, widen `--match`, or switch `--source wayback`.
- **Overwrite Conflict (Exit `7` / `GEHI_IO`)**: Never add `--overwrite` without explicit user consent; ask whether to replace or pick a new output path.
- **Non-native CRS without GDAL**: If user asks for `--crs EPSG:32650` etc. and `gehi doctor` reports `gdalwarp_path: null`, inform the user and offer native `EPSG:4326` (Google) / `EPSG:3857` (Wayback) output or installing GDAL.

## 4. Delivery & Quality Verification Checklist

Before declaring a download complete, inspect the JSON envelope and report:

- **Outputs**: Exact file path(s), CRS (`EPSG:4326` / `EPSG:3857` / target CRS), dimensions (`width × height × bands`), and size (`bytes_written`).
- **Date Honesty**: `actual_dates`, `exact_date_ratio`, `missing_tiles`, and `fallback_zoom_tiles` (for Esri Wayback, distinguish Wayback release date vs real satellite capture date `SRC_DATE` returned by `identify`).
- **Encoding Transparency**: `effective_compression` (`jpeg_passthrough` vs `deflate` fallback) and `grid_snapped_to_tiles` (`true` means extent snapped outward to 256 px tile boundaries).
- **Batch Completeness**: `succeeded` / `total` / `failed`, `job_dir`, and `failed_tasks.csv` path if `failed > 0` (with exact `--resume` command).
- **Visual Spot-Check (Optional)**: When the agent supports vision and the user cares about clouds/artifacts, pass `--preview-png ./preview.png` and inspect the rendered PNG.
