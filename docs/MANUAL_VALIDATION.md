# Manual Validation

This document describes the manual validation workflow for `gehi` on Windows.

## 1. Build and install

```powershell
cd gehi
python -m build
python -m venv .venv
.\.venv\Scripts\python.exe -m pip install --upgrade pip
.\.venv\Scripts\python.exe -m pip install .\dist\gehi-0.1.0-py3-none-any.whl
.\.venv\Scripts\python.exe -m gehi.cli --help
```

Pass criteria:

- build succeeds
- wheel installs cleanly
- `gehi --help` returns `0`

## 2. Workspace setup

Choose an isolated workspace:

```powershell
$workspace = "D:\Work\gehi_workspace_validation"
```

Use the example config:

```powershell
$config = ".\config\gehi.example.toml"
```

## 3. Sample import

```powershell
gehi --config $config --workspace $workspace samples import --input ..\1_Data\Envelop --limit 1
```

Pass criteria:

- `samples\samples.jsonl` exists
- at least one sample row is written

## 4. Direct scan smoke

Direct mode:

```powershell
$env:GEHI_PROXY__PRIMARY__PROXY_URL = ""
$env:GEHI_PROXY__SECONDARY__PROXY_URL = ""
```

Run a single-point scan:

```powershell
gehi --config $config --workspace $workspace scan run `
  --strategy point-set `
  --points center=0.5,0.5 `
  --sample-id plot_161 `
  --run-name validation_z18 `
  --min-zoom 18 `
  --max-zoom 18 `
  --min-date 1984/01/01 `
  --max-date 2026/12/31
```

Pass criteria:

- a `scan_runs/<run>` directory is created
- `scan_candidates.jsonl` is present

## 5. Download smoke

Build a batch:

```powershell
gehi --config $config --workspace $workspace tasks build --zoom 18 --scan-run validation_z18_<timestamp>
```

For speed validation, create or keep a small batch, then run:

```powershell
gehi --config $config --workspace $workspace download start --zoom 18 --batch-id 1 --workers 1 --bucket-mode sample
```

Pass criteria:

- `done_tasks > 0`
- `failed_tasks == 0` for the smoke task set
- `landing_segments\z18\batch_0001\*.segment` grows during execution

Recommended metrics to record:

- total downloaded tiles
- total downloaded bytes
- elapsed seconds
- average MB/s or MiB/s

## 6. Archive smoke

```powershell
gehi --config $config --workspace $workspace archive run --zoom 18 --batch-id 1
gehi --config $config --workspace $workspace status --zoom 18 --batch-id 1
gehi --config $config --workspace $workspace doctor --zoom 18 --batch-id 1
```

Pass criteria:

- batch phase becomes `archived`
- `landing_segments` active manifests are consumed
- `catalog\catalog.sqlite` contains `pack_files`, `object_entries`, `tile_entries`, `tile_sample_hits`

## 7. Export smoke

GeoPackage:

```powershell
gehi --config $config --workspace $workspace export gpkg --zooms 18 --sample-id plot_161 --replace
```

GeoTIFF:

```powershell
gehi --config $config --workspace $workspace export tif --zooms 18 --sample-id plot_161 --replace --compress jpeg --jpeg-quality 80
```

JPEG:

```powershell
gehi --config $config --workspace $workspace export jpg --zooms 18 --sample-id plot_161 --replace --quality 90 --optimize
```

Pass criteria:

- output files exist under `output/sample_geopackages`, `output/sample_geotiffs`, and `output/sample_jpegs`
- files open successfully in GIS or image viewers

## 8. Cleanup validation

After archive completes, confirm which directories are safe to remove:

- keep:
  - `packs/`
  - `catalog/catalog.sqlite`
- removable after archive:
  - `landing_segments/`
- removable if audit/restart history is not needed:
  - `task_batches/`
  - `scan_runs/`
  - `output/`
  - `catalog/metadata.sqlite`

## 9. Release checklist

- `python -m build`
- tests pass
- wheel install smoke passes
- real Windows smoke passes
- `dist/` contains both `sdist` and `wheel`
- GitHub release description is updated from `docs/RELEASE_NOTES_v0.1.0.md`
