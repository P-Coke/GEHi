# GEHi v1.1 Troubleshooting & Error Recovery

On failure, `gehi` outputs `ok: false` on stdout with `error: {code, message, retryable, hint, details}` and exits with a deterministic code. Always read `error.hint` and `error.details` before acting.

## Exit-Code & `GEHI_*` Self-Healing Matrix

| Exit | `error.code` | Retryable | Root Cause & Recovery |
| :--- | :--- | :--- | :--- |
| `0` | — | — | Command succeeded. Still verify `warnings[]`, `effective_compression`, `grid_snapped_to_tiles`, `missing_tiles`, `fallback_zoom_tiles`, `exact_date_ratio`, and `actual_dates` (plus `data.failed` on `batch`/multi-date). |
| `2` | `GEHI_INVALID_INPUT` | No | Bad coordinates (`lat,lon` swapped), non-ISO date, zoom `> 30` (Google) or `> 23` (Wayback), `--source all` passed to `download`, `dump`, or `batch --pack gpkg\|mbtiles` (note: `batch --pack tif --source all` IS supported for mixed dual-source GeoTIFF batches), `--fallback-levels > 8`, `--max-raster-mb 0`, invalid flag combo, or malformed JSONL/AOI/rules/proxy file. Fix args per `error.hint`. |
| `3` | `GEHI_NO_DATA` | No | No imagery matches AOI/zoom/date/policy. Run `gehi dates` or `gehi catalog --source all` to list real capture dates; switch `--match exact` to `on_or_before`/`closest`, widen `--max-date-diff-days`, lower `-z`, or set `--fallback-levels 1..2`. |
| `4` | `GEHI_BUDGET_EXCEEDED` | No | Tile count exceeds `--max-tiles` (default `5000`) or raster exceeds `--max-raster-mb` (default `512`). Read `error.details.{estimated_tiles, max_tiles, recommended_zoom}`: lower `-z` to `recommended_zoom`, shrink AOI, or ask the user before raising limits. |
| `5` | `GEHI_RATE_LIMITED` | Yes | Upstream HTTP 429/403/503 throttling. Run `gehi doctor`, lower `--max-concurrency` (e.g. `32`), add egress proxies (`--proxy` / `--proxy-file` / `GEHI_PROXIES`), and retry after cooldown. |
| `5` | `GEHI_NETWORK` | Yes | DNS, TLS, proxy, or timeout failure. Run `gehi doctor` with `--proxy <URL>`, `--proxy-file <FILE>`, or `--no-proxy`; increase `--timeout-secs` if high-latency. |
| `6` | `GEHI_PROTOCOL` | No | Unexpected `dbRoot.v5` or `qp-*` protobuf payload. Run `gehi doctor`, clear stale metadata via `gehi cache clear --scope meta`, and verify no proxy is intercepting/corrupting binary responses. |
| `7` | `GEHI_IO` | No | Output file or sidecar already exists (`.tif`, `.gpkg`, `.mbtiles`, `.tfw`, `.provenance.json`, `.stac.json`, `collection.json`, or `--preview-png` with `overwrite: false` in `error.details`), missing permissions, invalid path, or disk full. Pass `--overwrite` only when replacing intentionally, or choose a new `-o` path. |
| `130` | `GEHI_CANCELLED` | No* | Interrupted (`Ctrl+C`). SQLite caches and batch job ledger are flushed cleanly; re-run (or use `--resume <JOB_DIR>` for `batch`) to continue. |

## `gehi doctor` Diagnostic Checklist

Run `gehi doctor` **before** blind retries on any exit `5` or `6`:

- `data.healthy == false`: inspect `data.dbroot_error` and per-egress rows to distinguish proxy misconfiguration from upstream outage.
- `data.gdalwarp_path == null`: default `EPSG:4326` (Google) and `EPSG:3857` (Wayback) GeoTIFFs, streaming pure-Rust `--overviews`, `--stac`/`--out-stac`, and `--pack gpkg|mbtiles` all work without GDAL; only `--crs <EPSG:...>` reprojection requires `gdalwarp` on `PATH` (`--cog` uses `gdal_translate -of COG` when available, otherwise falls back to pure-Rust streaming tiled overviews).
- Compare `gehi doctor` vs `gehi --no-proxy doctor` vs `gehi --proxy http://127.0.0.1:10808 doctor` to isolate broken system proxies.

## Proxy & Multi-Egress Guidance

- Default mode honors system proxy settings unless `--no-proxy` is passed.
- `--no-proxy` forces direct connections and ignores system proxies, `--proxy`, `--proxy-file`, and `GEHI_PROXIES`.
- For large jobs or rate limits, supply multiple proxies via repeatable `--proxy http://127.0.0.1:10808 --proxy http://127.0.0.1:10809`, `GEHI_PROXIES`, or `--proxy-file ./proxies.toml` (supports `.txt`, `.json`, `.toml`), optionally adding `--include-direct`. Each egress runs its own HTTP/2 pool (CLI defaults: `connections=8`, AIMD `min=16, initial=48, max=512`; `gehi serve` interactive defaults: `connections=2`, `min=8, initial=48`, `--cache full` 2 GiB cap).
- Proxy credentials (`user:pass@`) are automatically redacted in logs, diagnostics, and error messages.

## `gehi serve` Security & Control-Plane Notes

- Binding `--host 0.0.0.0` (or any non-loopback address) with `--no-auth` fails fast with exit `2` unless `--allow-insecure-remote` is explicitly passed.
- CORS allows loopback origins (`localhost` / `127.0.0.1` / `::1`) only; external web origins cannot call local admin/export endpoints.
- `POST /api/config` rejects conflicting `{"no_proxy": true, "proxies": [...]}` with HTTP `400`; sending only `{"proxies": [...]}` cleanly clears a previous `no_proxy` flag.
- If `GET /api/dates?source=all` or `GET /api/point-dates?source=all` encounters a transient failure on one provider, the surviving provider still returns HTTP `200` with details in `warnings[]`.

## Batch Job Ledger & `--resume`

- Pass `--job-dir <DIR>` on `gehi batch` to persist `job_state.jsonl`, `failed_tasks.jsonl`, and `failed_tasks.csv`.
- To resume after interruption or partial failures, re-run with `--resume <DIR>` alongside the original `--tasks`/`--manifest` or `--aoi --spec`. Add `--retry-only-retryable` to retry only transient (`retryable: true`) failures while skipping permanent `GEHI_NO_DATA`/`GEHI_INVALID_INPUT` tasks.
- Mixed dual-source (`--source all --pack tif`) jobs share a single `job_state.jsonl` ledger across Google Earth and Esri Wayback tasks.

## Cache Hygiene

- **Default `--cache meta`**: writes only `meta.sqlite` (`dbRoot.v5` + `qp-*` packets) and **never creates `tiles.sqlite`**. Keep this default unless repeatedly re-mosaicking the same tiles across runs (`--cache full`).
- **Stale negative (404) or metadata entries**: run `gehi cache clear --scope negative` or `gehi cache clear --scope meta` (also `dbroot`, `packets`, `tiles`, `all`).
- **Disk control**: inspect with `gehi cache stats` and trim with `gehi cache prune --max-gb <F64>`.
