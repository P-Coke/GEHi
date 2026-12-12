# Changelog

All notable changes to **GEHi** are documented in this file.

## [1.1.0] - 2026-12-12

### Added
- **Unified Streaming TIFF IFD Reader & Pure-Rust Streaming Overviews**:
  - Consolidated duplicated Classic/BigTIFF header & IFD0 parsers into a single file-backed streaming `gehi_core::raster::TiffIfdReader` supporting Uncompressed, Deflate (with horizontal differencing), and JPEG-in-TIFF (`zune-jpeg`, including shared `JPEGTables` tag 347).
  - Upgraded pure-Rust overview/COG fallback (`build_overviews_pure_rust`) to stream IFD0 and pyramid levels stripe-by-stripe with automatic temp-file spill (`RasterPlane`) when intermediate levels exceed `max_raster_bytes` — unlocking pure-Rust overviews for JPEG/passthrough source GeoTIFFs and removing full-image RAM caps.
- **Explicit Compression & Snapping Telemetry + Selection Enhancements**:
  - Exposed backwards-compatible `effective_compression` and `grid_snapped_to_tiles` fields on `DownloadReport`, `ProvenanceReport`, and `WaybackDownloadReport` so callers can programmatically distinguish active `jpeg_passthrough` from automatic `deflate` fallback.
  - Added `SelectionRule::LatestN { n, min_coverage }`, `CatalogReport::merge`, `BatchDownloadTask.source`, and dual-source (`source="all"`) fallback compilation (`compile_selection_with_preferred_source`).
- **Esri Wayback Full-Stack Alignment**:
  - Added `WaybackDownloadOptions` and `WaybackClient::download_geotiff_with_options` with native `EPSG:3857` 256×256 `jpeg-passthrough` (zero decode / zero re-encode), `.tfw` world file, streaming `preview_png`, `provenance.json`, and `--crs` reprojection via `gdalwarp`.
  - Added `WaybackClient::plan_download`, `WaybackClient::read_array`, `WaybackClient::dump_tiles`, and `WaybackClient::fetch_unique_tiles_map`; wired `source="wayback"` into Python `plan` / `read_array` / `dump_tiles`, CLI `gehi download` / `gehi dump`, and upgraded CLI `gehi batch --source wayback` to cross-task tile-deduped concurrent execution.
- **STAC 1.0.0 Cloud-Native Metadata Export**:
  - Added pure-Rust `gehi_core::export::stac` (`StacItemInput`, `write_stac_item`, `write_stac_collection`) emitting STAC 1.0.0 Items & Collections with `proj:*` v1.1.0 extension, WGS84 footprints, and relative POSIX asset links.
  - Exposed `--stac` (`gehi download`), `--out-stac <DIR>` (`gehi batch`), `stac_json` (`Client.download_geotiff`), and `gehi.export_stac(...)` in Python.
- **Mixed Dual-Source Batch Routing & CLI/SDK Polish**:
  - Enabled per-task `source` (`google` / `wayback`) routing for `--pack tif` in both `gehi batch --source all` (CLI) and `Client.download_batch` (Python), preserving original task order, unified `JobLedger` / `--resume`, and combined STAC 1.0.0 Collection export (while keeping `--pack gpkg|mbtiles` single-source to preserve native CRS integrity).
  - Added upfront `--stac` overwrite protection (`GEHI_IO`, exit `7`) in `gehi download`, surfaced `compression`, `snapped`, Wayback sidecar paths, and STAC paths in `--format text`, consolidated shared file/path/raster helpers into `gehi_core::fs_util` and `gehi_core::raster::bounds_from_geotransform`, split oversized `wayback/geotiff.rs` and `cli/output.rs` modules, and synced `skills/gehi/` references to `v1.1`.
- **Distribution, Python Quality Gates & Live Protocol Canary**:
  - Added native Linux `aarch64` CLI binaries and `manylinux_2_28` `aarch64` wheels (`ubuntu-24.04-arm`) plus `publish-pypi` (PyPI OIDC Trusted Publishing guarded by `vars.ENABLE_PYPI_PUBLISH == 'true'`) to `.github/workflows/release.yml`.
  - Added `ruff check python examples` and `mypy python/gehi examples` gates to `.github/workflows/ci.yml` with matching `[tool.ruff]` / `[tool.mypy]` configuration in `pyproject.toml`.
  - Added weekly + manual `.github/workflows/live-smoke.yml` upstream protocol canary probing Google `dbRoot.v5` and Esri Wayback releases.

## [1.0.1] - 2026-12-12

### Fixed
- **CI & Cross-Platform Testing**:
  - Replaced hard `gdalinfo` panic in `wayback` integration test with pure-Rust `inspect_geotiff_metadata` assertions plus graceful GDAL skip (strictly enforced when `GEHI_REQUIRE_GDAL=1`).
  - Added `nasm` / `ninja-build` native dependencies and post-build wheel `pytest` smoke tests to `.github/workflows/release.yml`, and added `RUSTDOCFLAGS="-D warnings" cargo doc` and example compile checks to `.github/workflows/ci.yml`.
  - Resolved all `rustdoc` intra-doc link and HTML tag warnings across the workspace.
- **Python Examples & Documentation**:
  - Updated `README.md`, `examples/quick_download.py`, and `examples/batch_catalog_pipeline.py` to match the real `gehi.Client` method signatures and `dict` return schemas, backed by an automated `TestExamplesContract` test in `python/tests/test_gehi.py`.
  - Resolved conflicting license statement in `README_CN.md` (MIT only), synced `skills/gehi/SKILL.md` to `v1.0`, aligned `AimdController` doc comments with runtime constants, and documented `jpeg-passthrough` outward 256 px tile-snapping semantics.
- **Core Reliability, Concurrency & GIS Safety**:
  - Routed `egress_bbr_state` reads/writes through `SqliteWalStore`'s single-writer WAL actor and read pool, eliminating direct ad-hoc SQLite connections and lock contention under concurrent metadata writes.
  - Hardened pure-Rust COG/overview fallback with `CogOptions::max_raster_bytes` (`512 MiB` default) budget guard, 4-band RGBA + JPEG rejection, YCbCr photometric tag fix, and full `Average` / `Nearest` / `Bilinear` / `Cubic` resampling support.
  - Enabled per-layer `ogr2ogr` reprojection (`reproject_layer_to_geojson_wgs84`) for multi-layer/mixed-CRS `.gpkg` inputs and added explicit missing-`.prj` warnings/hints for Shapefiles.
  - Aligned `write_wayback_geotiff` overwrite refusal error code to `ErrorCode::Io` and offloaded CLI `apply_cog_or_overviews` to `tokio::task::spawn_blocking`.

### Performance & Refactoring
- Upgraded `WaybackClient::download_geotiff` to concurrent row-stripe streaming (`O(width)` RAM), added `WaybackClient::fetch_tiles_concurrent`, bucketed `write_wayback_geotiff` by tile row (`O(N)`), and upgraded `pack_google_mbtiles` to bounded concurrent XYZ rendering.
- Consolidated duplicated `select_wayback_release`, `sanitize_gpkg_table_name`, single-AOI `pack_*` helpers, and external GDAL/OGR binary discovery (`gehi_core::gdal`) into `gehi-core`.
- Split oversized monolithic modules (`engine/batch`, `raster/geotiff`, `provider/wayback`, `egress`, `export/cog`, `gehi-py/client`, `gehi-cli/commands/batch`) into cohesive submodules with 100% public API compatibility, and added `.gitattributes` and `.editorconfig`.

## [1.0.0] - 2026-12-09

Complete ground-up rewrite from C#/Python prototype (`v0.1.0`) into a modular Rust workspace (`gehi-core`, `gehi-cli`, `gehi-py`) with an `abi3-py39` Python wheel and Agent-native JSON CLI.

### Added
- **Pure-Rust Core Engine (`gehi-core`)**:
  - Native Keyhole `db=tm` (`dbRoot.v5` + 4-level BFS `qp-*` packet aggregation) and **Esri World Imagery Wayback** (`--source google|wayback|all`, native `EPSG:3857`) with parallel speculative segment skip-chain date discovery.
  - BoringSSL Chrome HTTP/2 (`wreq`) multi-egress pool (`--proxy`, `--proxy-file` txt/json/toml, `--include-direct`) with per-egress BBR/AIMD congestion control, cross-session BBR warm-start in `meta.sqlite`, Goodput-RTT-Error joint routing, and tail-latency hedging.
  - 3-tier cache (`moka` L1 + single-writer WAL SQLite L2/L3) defaulting strictly to `--cache meta` (never creating `tiles.sqlite` unless `--cache full`).
  - Native multi-format vector reader (`.geojson`, `.shp`, `.gpkg`, `.kml`, `.kmz`, `.wkt`) with automatic WGS84 reprojection and `--id-field` splitting.
  - Structured "Catalog -> Filter -> Download" pipeline (`gehi catalog`, `catalog.csv` with `select` column, `Year × Feature` coverage matrix CSV, provider include/exclude filters, declarative JSON selection rules).
  - Zero-decode, zero-reencode **`--compression jpeg-passthrough`** as the default GeoTIFF mode (with automatic graceful fallback to `deflate` when `--alpha`/`--clip`/`--crs`/`--fallback-levels`/`--preview-png`/`--overviews`/`--cog` is active), `zlib-rs` SIMD Deflate, `TileBufferPool`, and `mimalloc`.
  - Lossless multi-temporal **`--pack gpkg|mbtiles`** with atomic temp-file `MEMORY`-journal SQLite builds, streaming per-feature ready flush, pure-Rust overviews, and COG export.
  - Continuous sliding-window GeoTIFF batch scheduler with max-overlap greedy admission, persistent `JobLedger` (`job_state.jsonl`, `failed_tasks.jsonl`, `failed_tasks.csv`), and idempotent `--resume`.
- **Agent-Native CLI (`gehi-cli`)**: Strict single-line JSON stdout envelope, stderr-only progress/logs, deterministic exit codes (`0/2/3/4/5/6/7/130`), `--max-tiles 5000` guardrail.
- **Python SDK (`gehi-py`)**: Single `abi3-py39` wheel supporting Python 3.9–3.13+, NumPy array export, GeoDataFrame ingestion, full `.pyi` type stubs, and responsive `Ctrl+C` cancellation.
- **AI Agent Skill & CI/CD**: Progressive-disclosure `skills/gehi/SKILL.md` + `references/*.md`, GitHub Actions CI & cross-platform Release workflows, MIT License, and bilingual documentation.

## [0.1.0] - Legacy

- Initial prototype release (archived on the `legacy-v0.1` branch/tag).
