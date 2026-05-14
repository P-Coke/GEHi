# GEHI: Historical Google Earth Research Toolkit

`gehi` is a Windows-first Python package for historical Google Earth scan, download, archive, and export workflows in research settings.

It provides:

- a pure Python CLI: `gehi`
- file-based task batches and worker progress
- local `catalog.sqlite` and `metadata.sqlite`
- formal tile packs plus derived `gpkg`, `tif`, and `jpg` exports

## Showcase

`gehi` is built for reproducible batch download, not one-off screenshots.

- sample-driven scan, task materialization, download, archive, and export
- direct `z18` smoke run validated on a real sample with `5896` downloaded tiles
- formal outputs exported as `tif` and `jpg` from the archived catalog

Real `z18` preview from the validation run:

![GEHI z18 preview](docs/images/demo_plot_161_z18_preview.jpg)

## Status

- Supported platform: Windows-first
- Package maturity: stable GitHub release target
- Intended audience: research operators and engineering maintainers

## Install

```powershell
cd gehi
pip install -e .
```

For release artifacts:

```powershell
python -m build
```

Build artifacts are kept in:

```text
dist/
```

## Configuration

Example config:

```text
config/gehi.example.toml
```

Default workspace in the example config:

```text
../workspace
```

Sensitive values should be injected through `GEHI_*` environment variables.

Example:

```powershell
$env:GEHI_PROXY__PRIMARY__SECRET = "your-secret"
$env:GEHI_PROXY__SECONDARY__SECRET = "your-secret"
```

## Quick Start

Import samples:

```powershell
gehi --config .\config\gehi.example.toml --workspace ..\workspace samples import --input ..\1_Data\Envelop
```

Run scan:

```powershell
gehi --config .\config\gehi.example.toml --workspace ..\workspace scan run --strategy grid --run-name envelop_scan
```

Build and split a batch:

```powershell
gehi --config .\config\gehi.example.toml --workspace ..\workspace tasks build --zoom 18
gehi --config .\config\gehi.example.toml --workspace ..\workspace tasks split --zoom 18 --batch-id 1 --workers 2 --bucket-mode sample
```

Download, archive, and inspect:

```powershell
gehi --config .\config\gehi.example.toml --workspace ..\workspace download start --zoom 18 --batch-id 1 --workers 2
gehi --config .\config\gehi.example.toml --workspace ..\workspace archive run --zoom 18 --batch-id 1
gehi --config .\config\gehi.example.toml --workspace ..\workspace status --zoom 18 --batch-id 1
```

Exports:

```powershell
gehi --config .\config\gehi.example.toml --workspace ..\workspace export gpkg --zooms 18 --sample-id plot_161
gehi --config .\config\gehi.example.toml --workspace ..\workspace export tif --zooms 18 --sample-id plot_161 --compress jpeg --jpeg-quality 80
gehi --config .\config\gehi.example.toml --workspace ..\workspace export jpg --zooms 18 --sample-id plot_161 --quality 92 --optimize
```

## Data Model

Workspace layout:

- `samples/`
- `scan_runs/`
- `task_batches/`
- `landing_segments/`
- `packs/`
- `catalog/`
- `output/`
- `logs/`

Permanent results:

- `packs/`
- `catalog/catalog.sqlite`

Temporary or reproducible data:

- `landing_segments/`
- `task_batches/`
- `scan_runs/`
- `output/`
- `catalog/metadata.sqlite`

## Limitations

- Windows-first support only
- Real network integration is not exercised in CI
- Export runtime depends on a working Windows GIS stack

## Release and Validation Docs

- Release notes draft: `docs/RELEASE_NOTES_v0.1.0.md`
- Manual validation workflow: `docs/MANUAL_VALIDATION.md`
- Direct z18 smoke demo: `docs/DEMO_DIRECT_Z18_SMOKE.md`
- Release upload checklist: upload `dist/gehi-0.1.0.tar.gz` and `dist/gehi-0.1.0-py3-none-any.whl` to the GitHub Release created from tag `v0.1.0`
