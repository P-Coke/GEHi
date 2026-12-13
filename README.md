# GEHi

[![CI](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml/badge.svg)](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/gehi)](https://pypi.org/project/gehi/)
[![Release](https://img.shields.io/github/v/release/P-Coke/GEHi)](https://github.com/P-Coke/GEHi/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Python](https://img.shields.io/badge/python-3.9%2B%20(abi3)-blue)](pyproject.toml)

**English | [简体中文](README_CN.md)**

High-performance Rust engine, Agent-native JSON CLI, and `abi3-py39` Python SDK for **Google Earth Historical Imagery** (`EPSG:4326`) and **Esri World Imagery Wayback** (`EPSG:3857`).

## Highlights

- **Fast & Lean**: BoringSSL HTTP/2 multi-proxy pool with BBR warm-start, zero-reencode **`jpeg-passthrough`** GeoTIFF by default (auto-falls back to `deflate` when modifying pixels), streaming pure-Rust COG overviews, and metadata-only default cache (`--cache meta`).
- **Dual Sources**: Unified `--source google|wayback|all` across `dates`, `catalog`, `plan`, `download`, `read_array`, `dump`, and mixed-source `batch`.
- **Catalog → Filter → Batch**: Multi-format vectors (`.geojson`/`.shp`/`.gpkg`/`.kml`/`.kmz`/`.wkt`), `catalog.csv` + coverage matrix, declarative `--spec` rules, sliding-window scheduler, and millisecond `--resume`.
- **Cloud-Native & GIS-Ready**: Lossless multi-temporal `--pack gpkg|mbtiles`, `--cog` / `--overviews`, built-in **STAC 1.0.0** export (`--stac` / `--out-stac` / `gehi.export_stac`), and a local **`gehi serve`** HTTP XYZ/WMTS 512px tile & control-plane server for real-time QGIS/desktop GIS browsing.
- **Agent-Native**: Single-line JSON stdout envelope, deterministic exit codes (`0/2/3/4/5/6/7/130`), `--max-tiles 5000` guardrail, and a lean progressive-disclosure Agent Skill.

## Install

**Python SDK (PyPI)** — Python 3.9–3.13+ (Windows / Linux x86_64 & ARM64 / macOS):
```bash
pip install gehi
```

**CLI Binary** — single-file `gehi` / `gehi.exe` from [GitHub Releases](https://github.com/P-Coke/GEHi/releases).

**AI Agent Skill (One-Sentence Install)** — tell your agent *"Install this skill: https://github.com/P-Coke/GEHi"*, or run:
```bash
npx skills add P-Coke/GEHi -g
python <installed-skill-dir>/scripts/ensure_gehi.py --install cli
```
*(Claude Code: `/plugin marketplace add P-Coke/GEHi` → `/plugin install gehi@gehi`. Zero-Node fallback & agent paths: [docs/agent-skill.md](docs/agent-skill.md).)*

## Quick Start

```bash
# Check connectivity, proxies, cache & optional GDAL
gehi doctor

# Discover dates across Google Earth + Esri Wayback
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 --source all --from 2018-01-01

# Download zero-reencode GeoTIFF + STAC 1.0.0 Item
gehi download --bbox 116.385,39.900,116.400,39.915 -z 18 --date 2024-12-07 --stac -o scene.tif

# Start local XYZ / WMTS (512px 96 DPI) tile & control-plane server for QGIS
gehi serve --port 8765 --no-auth
```

```python
import gehi

with gehi.Client() as client:
    avail = client.query_availability((116.385, 39.900, 116.400, 39.915), zoom=17, source="all")
    report = client.download_geotiff(
        (116.385, 39.900, 116.400, 39.915), zoom=18, date="2024-12-07", out_path="scene.tif", stac_json=True
    )
    print(report["width"], report["height"], report["effective_compression"])
```

## Benchmarks

Windows x86_64, single proxy, `--cache meta`, 0 throttles / 0 errors:

| Workload | Result | Notes |
| :--- | :--- | :--- |
| 2,296 z18 tiles (14336×10496 px), `jpeg-passthrough` | **5.77 s** (398 tiles/s) | 44.1 MiB (6.8× smaller than Deflate), 180.6 MiB RSS |
| 100 polygons × 3 dates (`batch --pack gpkg`, cold) | **11.39 s** (100/100) | Atomic streaming SQLite, zero temp residue |
| Batch `--resume` (100/100 completed) | **85 ms** (3.1 MiB RSS) | 0 HTTP requests, idempotent skip |
| Esri Wayback `dates` (parallel skip-chain) | **3.44 s** (14 releases) | ~7–8× faster than serial scan |

## Documentation

| Topic | Guide |
| :--- | :--- |
| CLI subcommands, flags, `--spec` & `--proxy-file` | [skills/gehi/references/recipes.md](skills/gehi/references/recipes.md) |
| Python SDK (Tier 1–3, NumPy, GeoDataFrame, STAC) | [skills/gehi/references/python-api.md](skills/gehi/references/python-api.md) |
| Exit codes, diagnostics, proxy pools & `--resume` | [skills/gehi/references/troubleshooting.md](skills/gehi/references/troubleshooting.md) |
| AI Agent Skill install, workflow & architecture | [docs/agent-skill.md](docs/agent-skill.md) · [skills/gehi/SKILL.md](skills/gehi/SKILL.md) |
| Runnable Python examples | [examples/quick_download.py](examples/quick_download.py) · [examples/batch_catalog_pipeline.py](examples/batch_catalog_pipeline.py) |
| Build from source & workspace architecture | [docs/development.md](docs/development.md) |
| Release notes | [CHANGELOG.md](CHANGELOG.md) |

## Credits & License

Inspired by [GEHistoricalImagery](https://github.com/Mbucari/GEHistoricalImagery). Intended for academic research, education, and compliant geospatial analysis; imagery copyrights remain with their respective providers. Licensed under [MIT](LICENSE).
