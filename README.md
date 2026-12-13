# GEHi — Google Earth & Esri Wayback Historical Imagery Engine

[![CI](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml/badge.svg)](https://github.com/P-Coke/GEHi/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/P-Coke/GEHi)](https://github.com/P-Coke/GEHi/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Python](https://img.shields.io/badge/python-3.9%2B%20(abi3)-blue)](pyproject.toml)
[![Rust](https://img.shields.io/badge/rust-1.88%2B-orange)](Cargo.toml)

**English | [简体中文](README_CN.md)**

**GEHi** is a high-performance Rust engine, Agent-native JSON CLI, and `abi3-py39` Python SDK for querying and downloading **Google Earth Historical Imagery** and **Esri World Imagery Wayback** — built for remote sensing pipelines, scientific batch workflows, and AI agents.

---

## Highlights (v1.1)

- **Blazing Throughput & Low Footprint**:
  - BoringSSL Chrome HTTP/2 (`wreq`) + per-egress BBR/AIMD congestion control + **BBR cross-session warm-start** (`meta.sqlite`) + **Goodput-RTT joint routing** + **tail-latency hedging**.
  - Default **`--compression jpeg-passthrough`** for **both Google Earth (`EPSG:4326`) and Esri Wayback (`EPSG:3857`)**: zero-decode, zero-reencode raw JPEG tiles written directly into 256×256 tiled `YCbCr JPEG` GeoTIFF (**6.8× smaller**, **2.0× lower RAM**, **~26% faster end-to-end** vs Deflate), snapping the output extent outward to exact 256 px tile boundaries. Automatically falls back to pixel-exact `deflate` whenever pixel-modifying options (`--alpha`, `--clip`, `--crs`, `--fallback-levels`, `--preview-png`, `--overviews`, `--cog`) are enabled, and explicitly reports `effective_compression` & `grid_snapped_to_tiles`.
  - Streaming file-backed `TiffIfdReader` + stripe-by-stripe pure-Rust overview/COG builder with automatic temp-file spill (supports JPEG/passthrough source GeoTIFFs without full-image RAM caps).
  - Default **`--cache meta`**: caches only `meta.sqlite` (`dbRoot.v5` + `qp-*` packets + BBR warm-start); never creates `tiles.sqlite` unless `--cache full` is explicitly requested.
- **Structured "Catalog → Filter → Download" Pipeline**:
  - `gehi catalog` runs a single joint 4-level BFS `qp-*` pass across all vector features and exports `catalog.csv` (with a `select` column for Excel/Pandas/Agent curation) plus a `Year × Feature` coverage matrix CSV.
  - Supports `--provider-include` / `--provider-exclude` regex/substring filters, declarative JSON selection specs (`--spec`: `yearly` / `date_window` / `exact_dates` / `latest_n`), and dual-source fallback compilation.
- **Multi-Format Vector Support & STAC 1.0.0 Export**:
  - Native `.geojson`, `.shp`, `.gpkg`, `.kml`, `.kmz`, `.wkt` with automatic WGS84 reprojection and `--id-field` multi-feature splitting (`gehi.read_features` & `gehi.features_from_geodataframe` in Python).
  - Built-in pure-Rust **STAC 1.0.0** Item & Collection exporter (`--stac`, `--out-stac`, `gehi.export_stac`) with `proj:*` v1.1.0 extension and relative POSIX asset links.
- **Dual Historical Imagery Sources**:
  - Unified `--source google|wayback|all` interface covering **Google Earth** (Keyhole `EPSG:4326`, zoom `0..=30`) and **Esri World Imagery Wayback** (native `EPSG:3857`, zoom `0..=23`) across `dates`, `catalog`, `plan`, `download`, `read_array`, `dump`, and cross-task tile-deduped concurrent `batch`.
- **Industrial Batch Scheduler & Lossless Packaging**:
  - Continuous sliding window + max-overlap greedy admission for GeoTIFF batches, streaming per-feature ready flush for lossless multi-temporal **`--pack gpkg|mbtiles`**, multi-proxy pools (`--proxy`, `--proxy-file` txt/json/toml, `--include-direct`), persistent `JobLedger` (`job_state.jsonl`, `failed_tasks.csv/jsonl`), and millisecond idempotent `--resume`.
- **Agent-Native CLI & Progressive Skill**:
  - Single-line JSON envelope on `stdout`, progress/logs on `stderr`, deterministic exit codes (`0/2/3/4/5/6/7/130`), `--max-tiles 5000` budget guardrail, and a lean progressive-disclosure AI Agent skill at [skills/gehi/SKILL.md](skills/gehi/SKILL.md).

---

## Verified Benchmarks

Measured on Windows x86_64 over a single local proxy (`--cache meta`, 0 throttles, 0 errors):

| Workload | Result | Notes |
| :--- | :--- | :--- |
| **2,296 z18 tiles (46.2 MB, 14336×10496 px)**, default `jpeg-passthrough` + BBR warm-start | **5.77 s** (**398 tiles/s**, **22.97 MB/s peak**) | **44.09 MiB** output (6.8× smaller than Deflate), **180.6 MiB** peak RSS, `gdalinfo` 0 warnings |
| **100 polygons × 3 dates = 300 layers**, `batch --pack gpkg` (cold cache) | **11.39 s** (**100/100 `.gpkg`**) | Streaming per-feature atomic SQLite writes, 0 `-wal`/`-shm`/`.tmp` residue |
| **Batch `--resume`** (100/100 completed) | **85 ms** (3.1 MiB RSS) | 0 HTTP requests, idempotent skip |
| **Esri Wayback `dates`** (parallel segment skip-chain) | **3.44 s** (14 unique releases) | **~7–8× faster** than serial skip-chain (~25–30 s) |

---

## Installation

### Install as AI Agent Skill (One-Sentence Install)

Tell your AI coding agent (Claude Code, Codex, Cursor, Antigravity, Windsurf, OpenCode, etc.):

> *"Install this skill: https://github.com/P-Coke/GEHi"*

**Agent-Executable Install Protocol** (for agents installing automatically):

1. **Install the skill folder** (`skills/gehi/`):
   - **Universal (`npx skills`, recommended — 40+ agents)**:
     ```bash
     npx skills add P-Coke/GEHi -g
     ```
   - **Claude Code native plugin**:
     ```text
     /plugin marketplace add P-Coke/GEHi
     /plugin install gehi@gehi
     ```
   - **Zero-Node fallback** (copy `skills/gehi/` via git sparse-checkout into the target agent's skills directory — `.agents/skills/gehi`, `~/.claude/skills/gehi`, `~/.codex/skills/gehi`, `~/.cursor/skills/gehi`, or `~/.gemini/config/skills/gehi`):
     ```bash
     git clone --depth 1 --filter=blob:none --sparse https://github.com/P-Coke/GEHi.git /tmp/gehi-skill && \
       git -C /tmp/gehi-skill sparse-checkout set skills/gehi
     ```
2. **Bootstrap the `gehi` CLI runtime** (single-file binary + `SHA256SUMS.txt` verification; touches zero Python environments):
   ```bash
   python <installed-skill-dir>/scripts/ensure_gehi.py --install cli
   ```
   *(If Python is unavailable, download the platform binary directly from [GitHub Releases](https://github.com/P-Coke/GEHi/releases). Only install the Python SDK via `pip install gehi` when a task requires NumPy/GeoPandas/custom Python scripts.)*

### Python SDK (PyPI) & Prebuilt CLI Releases

```bash
# Python SDK (abi3-py39 wheel for Python 3.9–3.13+, Windows / Linux x86_64 & ARM64 / macOS)
pip install gehi
```

Download prebuilt single-file CLI binaries (`gehi.exe` / `gehi`) directly from [GitHub Releases](https://github.com/P-Coke/GEHi/releases).

### Build from Source

Prerequisites: Rust ≥ `1.88` (Edition 2024), `cmake`, `perl`, `nasm`, `clang`/`libclang` (for BoringSSL via `wreq`), and Python ≥ `3.9` + `maturin>=1.7` (for the Python wheel).

```bash
# 1. Build release CLI
cargo build --release -p gehi-cli

# 2. Build & install Python abi3 wheel (compatible with Python 3.9–3.13+)
maturin build --release -m crates/gehi-py/Cargo.toml --out target/wheels
pip install target/wheels/gehi-*.whl

# 3. Run test suites
cargo test --workspace
pytest python/tests/test_gehi.py -v
```

---

## Quick Start

### CLI

```bash
# 1. Check connectivity, proxy pool, cache, and optional GDAL tools
gehi doctor

# 2. Discover historical dates from both Google Earth and Esri Wayback
gehi dates --bbox 116.385,39.900,116.400,39.915 -z 17 --source all --from 2018-01-01

# 3. Download a zero-reencode tiled GeoTIFF (default: jpeg-passthrough)
gehi download --bbox 116.385,39.900,116.400,39.915 -z 18 --date 2024-12-07 -o scene.tif --provenance

# 4. Industrial 100-polygon pipeline: Catalog -> CSV/Matrix -> Lossless Multi-Temporal GPKG Batch + Resume
gehi catalog --aoi plots.shp --id-field plot_id -z 18 --from 2020-01-01 \
  --out-csv catalog.csv --out-matrix matrix.csv

gehi batch --tasks catalog.csv --aoi plots.shp --id-field plot_id \
  --pack gpkg --job-dir ./job_run --proxy-file proxies.txt -o ./out_gpkg

# Resume any failed/interrupted tasks in milliseconds
gehi batch --tasks catalog.csv --aoi plots.shp --id-field plot_id \
  --pack gpkg --job-dir ./job_run --resume ./job_run -o ./out_gpkg
```

### Python SDK

See [examples/quick_download.py](examples/quick_download.py) and [examples/batch_catalog_pipeline.py](examples/batch_catalog_pipeline.py):

```python
import gehi

with gehi.Client(proxies=["http://127.0.0.1:10808"]) as client:  # default cache_mode="meta"
    avail = client.query_availability(
        aoi=(116.385, 39.900, 116.400, 39.915),
        zoom=17,
        source="all",
    )
    print("Google dates:", len(avail["google"]["dates"]))
    print("Wayback dates:", len(avail["wayback"]["dates"]))

    report = client.download_geotiff(
        aoi=(116.385, 39.900, 116.400, 39.915),
        zoom=18,
        date="2024-12-07",
        out_path="scene.tif",
        overwrite=True,
    )
    print(report["width"], report["height"], report["bytes_written"])
```

---

## Workspace Architecture

```text
GEHi/
├── Cargo.toml                  # Rust workspace (v1.1.0, edition 2024, MSRV 1.88)
├── pyproject.toml              # maturin abi3-py39 wheel config
├── .claude-plugin/             # Claude Code plugin & marketplace manifests
├── crates/
│   ├── gehi-core/              # Core async engine (Keyhole, Wayback, vector, egress, cache, raster, export)
│   ├── gehi-cli/               # Agent-native JSON CLI (`gehi`)
│   └── gehi-py/                # PyO3 abi3-py39 Python extension (`gehi._gehi`)
├── python/                     # Python package, type stubs (.pyi), pytest & skill contract suites
├── examples/                   # Runnable Python workflow examples
└── skills/gehi/                # Strict progressive-disclosure AI Agent Skill (scripts, assets, references, evals)
```

Full Chinese documentation is available in [README_CN.md](README_CN.md), and AI Agent recipes/troubleshooting live under [skills/gehi/](skills/gehi/SKILL.md).

---

## Credits & Disclaimer

- **Credits**: Inspired by open-source Keyhole protocol research including [GEHistoricalImagery](https://github.com/Mbucari/GEHistoricalImagery).
- **Disclaimer**: GEHi is intended strictly for academic research, education, and compliant geospatial analysis. All imagery copyrights and terms of service remain with their respective providers (Google, Maxar, Airbus, CNES, Esri, etc.). Users are responsible for complying with applicable laws and provider terms.
- **License**: Released under the [MIT License](LICENSE).
