# Direct z18 Smoke Demo

This document records a minimal end-to-end validation run for `gehi` on Windows using direct network mode and a single z18 task.

## Goal

Validate the full chain on a small, real example:

1. import one sample
2. run a one-point z18 scan
3. build a task batch
4. execute one real z18 download task
5. archive the resulting segment
6. export derived outputs

## Environment

- Date: 2026-05-14
- Platform: Windows
- Package root: `D:\Project\Shrub\gehi`
- Workspace: `D:\Project\Shrub\gehi_workspace_demo_final`
- Network mode: direct

## Commands

Import one sample:

```powershell
gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  samples import --input ..\1_Data\Envelop\Shrub_manual_Envelopel.shp --limit 1
```

Run one-point z18 scan:

```powershell
$env:GEHI_PROXY__PRIMARY__PROXY_URL = ""
$env:GEHI_PROXY__SECONDARY__PROXY_URL = ""

gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  scan run --strategy point-set --points center=0.5,0.5 --sample-id plot_161 `
  --run-name demo_final_z18 --min-zoom 18 --max-zoom 18 `
  --min-date 1984/01/01 --max-date 2026/12/31
```

Build a z18 batch, then keep one task for the smoke run:

```powershell
gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  tasks build --zoom 18 --scan-run demo_final_z18_<timestamp> --min-points-hit 1
```

Run the single-task download:

```powershell
gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  download start --zoom 18 --batch-id 2 --workers 1 --bucket-mode sample
```

Archive and export:

```powershell
gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  archive run --zoom 18 --batch-id 2

gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  export tif --zooms 18 --sample-id plot_161 --replace --compress jpeg --jpeg-quality 80

gehi --config .\config\gehi.example.toml --workspace D:\Project\Shrub\gehi_workspace_demo_final `
  export jpg --zooms 18 --sample-id plot_161 --replace --quality 90 --optimize --no-progressive
```

## Observed results

Sample import:

- `shapefiles = 1`
- `features_imported = 1`

z18 scan:

- `features = 1`
- `scan_points_per_feature = 1`
- `total_info_records = 10`
- `total_candidates = 10`

Single-task download:

- task id: `plot_161|2010/10/16|z18`
- `done_tasks = 1`
- `failed_tasks = 0`
- `downloaded_tiles = 5896`
- `downloaded_bytes = 62055423`

Archive final catalog state:

- `pack_files = 1`
- `object_entries = 5896`
- `tile_entries = 5896`
- `tile_sample_hits = 5896`

Exports observed:

- GeoTIFF outputs under `output/sample_geotiffs/z18/`
- JPEG outputs under `output/sample_jpegs/z18/`
- Example files:
  - `plot_161_20101016_z18.tif`
  - `plot_161_20101016_z18.jpg`

## Notes

- Direct mode is configured by leaving `GEHI_PROXY__PRIMARY__PROXY_URL` and `GEHI_PROXY__SECONDARY__PROXY_URL` empty.
- The export step emitted more than one output date because the archived formal data for this single task contains multiple `actual_date` values discovered during download.
- This demo is intended for smoke validation and GitHub documentation, not as a benchmark or a full production batch.
