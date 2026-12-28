# GEHi

[![CI](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml/badge.svg)](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/gehi)](https://pypi.org/project/gehi/)
[![Release](https://img.shields.io/github/v/release/P-Coke/GEHi)](https://github.com/P-Coke/GEHi/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**English | [简体中文](README_CN.md)**

Fast, lightweight toolkit for browsing, querying, and downloading **Google Earth** and **Esri World Imagery Wayback** historical satellite imagery.

This repository consists of four modules:

1. [AI Agent Skill](#1-ai-agent-skill) (`skills/gehi/`)
2. [QGIS Plugin](#2-qgis-plugin) (`qgis/gehi_qgis/`)
3. [CLI](#3-cli) (`crates/gehi-cli/`)
4. [Python Library](#4-python-library) (`crates/gehi-py/`)

---

## 1. AI Agent Skill

Enable AI coding agents (Claude Code, Codex, Cursor, Antigravity, etc.) to search historical dates, plan tile budgets, and download imagery on demand.

```bash
npx skills add P-Coke/GEHi -g
python <installed-skill-dir>/scripts/ensure_gehi.py --install cli
```

- Claude Code: `/plugin marketplace add P-Coke/GEHi` → `/plugin install gehi@gehi`
- Skill entry & setup guide: [skills/gehi/SKILL.md](skills/gehi/SKILL.md) · [docs/agent-skill.md](docs/agent-skill.md)

## 2. QGIS Plugin

Interactive historical imagery browser and exporter for **QGIS 3.40–4.0+** (`qgis/gehi_qgis/`, Qt5 & Qt6 compatible, zero third-party Python dependencies):

- Floating or docked dual-source timeline HUD (Google Earth, Esri Wayback, and aggregated mode) with timelapse playback and zoom lock
- A/B swipe & blink comparison, Tile QA Grid overlay, snapshot layers, and `.qgz` project auto-reconnect
- Click-to-identify probe with tile boundary highlight, multi-temporal filmstrip, and expandable multi-zoom metadata tree
- Built-in quick export dialog, settings/diagnostics panel, and 4 Processing Toolbox algorithms (`download`, `catalog`, `batch`, `qa_grid`)

**Install (choose either method):**

1. **QGIS Plugin Repository (recommended, auto-updates)**: Open **Plugins → Manage and Install Plugins → Settings → Add...** and enter:
   ```text
   https://github.com/P-Coke/GEHi/releases/latest/download/plugins.xml
   ```
   Then search and install **GEHi Historical Imagery**.
2. **Install from ZIP**: Download `gehi_qgis-<version>.zip` from [GitHub Releases](https://github.com/P-Coke/GEHi/releases) and install via **Plugins → Manage and Install Plugins → Install from ZIP**.

Press `Ctrl+Alt+G` (or click the GEHi toolbar icon) to launch; if the `gehi` CLI binary is not yet installed, the plugin can download and verify it automatically on first use.

## 3. CLI

Single-file cross-platform binary (`gehi` / `gehi.exe`) available from [GitHub Releases](https://github.com/P-Coke/GEHi/releases).

```bash
# Check environment & connectivity
gehi doctor

# Query available dates across Google Earth and Esri Wayback
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 --source all

# Download GeoTIFF (also supports --cog, --pack gpkg|mbtiles, --stac)
gehi download --bbox 116.385,39.900,116.400,39.915 -z 18 --date 2024-12-07 -o scene.tif

# Start local XYZ / WMTS tile service for GIS desktop apps
gehi serve --port 8765 --no-auth
```

Full command reference & batch workflows: [skills/gehi/references/recipes.md](skills/gehi/references/recipes.md)

## 4. Python Library

Native Python wheel for Python 3.9+ (Windows / Linux / macOS):

```bash
pip install gehi
```

```python
import gehi

with gehi.Client() as client:
    dates = client.query_availability((116.385, 39.900, 116.400, 39.915), zoom=17, source="all")
    report = client.download_geotiff(
        (116.385, 39.900, 116.400, 39.915), zoom=18, date="2024-12-07", out_path="scene.tif"
    )
    print(report["width"], report["height"], report["out_path"])
```

Supports NumPy array reads (`read_array`), GeoPandas/vector multi-feature catalogs, batch exports, point identification (`identify_point`), and STAC output. See [skills/gehi/references/python-api.md](skills/gehi/references/python-api.md) and [examples/](examples/).

---

## More Docs

- [Troubleshooting & Exit Codes](skills/gehi/references/troubleshooting.md)
- [Building from Source](docs/development.md)
- [Changelog](CHANGELOG.md)

## License

Intended for academic research, education, and compliant geospatial analysis; imagery copyrights remain with their respective providers. Licensed under [MIT](LICENSE).
