"""Thread-safe synchronous HTTP client and pure geospatial helpers for QGIS Processing.

QGIS Processing executes `processAlgorithm()` on background worker threads where
Qt's `QNetworkAccessManager` must not be shared across threads. This module uses
Python's standard-library `urllib.request` so every Processing algorithm remains
zero-dependency, thread-safe, and cleanly cancellable.
"""

from __future__ import annotations

import csv
import json
import math
import re
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any
from urllib.parse import urlencode

from ..core.state import ServerInfo

try:
    from qgis.core import (
        QgsCoordinateReferenceSystem,
        QgsCoordinateTransform,
        QgsCoordinateTransformContext,
        QgsGeometry,
        QgsRectangle,
    )
except Exception:  # pragma: no cover - allows standalone unit tests outside QGIS
    QgsCoordinateReferenceSystem = None  # type: ignore[assignment]
    QgsCoordinateTransform = None  # type: ignore[assignment]
    QgsCoordinateTransformContext = None  # type: ignore[assignment]
    QgsGeometry = None  # type: ignore[assignment]
    QgsRectangle = None  # type: ignore[assignment]

CATALOG_CSV_COLUMNS: tuple[str, ...] = (
    "feature_id",
    "source",
    "date",
    "year",
    "month",
    "provider_id",
    "provider_name",
    "coverage_ratio",
    "exact_tiles",
    "total_tiles",
    "zoom",
    "select",
)

_FILENAME_UNSAFE_RE = re.compile(r"[^A-Za-z0-9._-]+")


class ServerHttpError(RuntimeError):
    """Error raised when a local `gehi serve` HTTP call or background job fails."""

    def __init__(self, message: str, status_code: int = 0, body: str = "") -> None:
        super().__init__(message)
        self.status_code: int = int(status_code)
        self.body: str = body


def _extract_error_detail(body: str, fallback: str) -> str:
    if body:
        try:
            parsed = json.loads(body)
            if isinstance(parsed, dict):
                for key in ("error", "message", "detail"):
                    val = parsed.get(key)
                    if isinstance(val, str) and val.strip():
                        return val.strip()
        except Exception:
            pass
        snippet = body.strip()
        if snippet:
            return snippet[:300]
    return fallback


class SyncGehiHttpClient:
    """Synchronous stdlib HTTP client for `gehi serve` REST and async job endpoints."""

    def __init__(self, server: ServerInfo, timeout: float = 60.0) -> None:
        self._server = server
        self._timeout = float(timeout)

    @property
    def server(self) -> ServerInfo:
        return self._server

    def _build_url(self, path: str, params: dict[str, Any] | None = None) -> str:
        base = self._server.url.rstrip("/")
        norm_path = path if path.startswith("/") else f"/{path}"
        url = f"{base}{norm_path}"
        if params:
            clean = {
                str(k): str(v)
                for k, v in params.items()
                if v is not None and str(v) != ""
            }
            if clean:
                url = f"{url}?{urlencode(clean)}"
        return url

    def _request_json(
        self,
        method: str,
        path: str,
        *,
        params: dict[str, Any] | None = None,
        payload: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        url = self._build_url(path, params=params)
        headers: dict[str, str] = {"Accept": "application/json"}
        if self._server.token:
            headers["X-GEHi-Token"] = self._server.token

        body_bytes: bytes | None = None
        if payload is not None:
            body_bytes = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(url, data=body_bytes, headers=headers, method=method)
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(req, timeout=self._timeout) as resp:
                status = int(getattr(resp, "status", 200) or 200)
                raw_bytes = resp.read()
        except urllib.error.HTTPError as exc:
            raw_body = ""
            try:
                raw_body = exc.read().decode("utf-8", errors="replace")
            except Exception:
                pass
            detail = _extract_error_detail(raw_body, str(exc.reason or exc))
            raise ServerHttpError(
                f"HTTP {exc.code} for {method} {path}: {detail}",
                status_code=int(exc.code),
                body=raw_body,
            ) from exc
        except urllib.error.URLError as exc:
            reason = str(exc.reason or exc)
            raise ServerHttpError(
                f"Connection error for {method} {path}: {reason}",
                status_code=0,
                body=reason,
            ) from exc
        except OSError as exc:
            raise ServerHttpError(
                f"Request error for {method} {path}: {exc}",
                status_code=0,
                body=str(exc),
            ) from exc

        raw_text = raw_bytes.decode("utf-8", errors="replace").strip()
        if not raw_text:
            return {}
        try:
            parsed = json.loads(raw_text)
        except json.JSONDecodeError as exc:
            raise ServerHttpError(
                f"Invalid JSON response for {method} {path}: {exc}",
                status_code=status,
                body=raw_text,
            ) from exc
        if not isinstance(parsed, dict):
            raise ServerHttpError(
                f"Expected JSON object response for {method} {path}",
                status_code=status,
                body=raw_text,
            )
        return parsed

    def get_json(self, path: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        return self._request_json("GET", path, params=params)

    def post_json(self, path: str, payload: dict[str, Any]) -> dict[str, Any]:
        return self._request_json("POST", path, payload=payload)

    def delete_json(self, path: str) -> dict[str, Any]:
        return self._request_json("DELETE", path)

    def _cancel_job_best_effort(self, job_id: str) -> None:
        try:
            self.delete_json(f"/api/jobs/{job_id}")
        except ServerHttpError:
            pass

    def run_job(
        self,
        start_path: str,
        payload: dict[str, Any],
        feedback: Any = None,
        poll_interval: float = 0.25,
    ) -> dict[str, Any]:
        """Submits an asynchronous server job, tracks progress/cancel, and returns `result`."""
        start_resp = self.post_json(start_path, payload)
        job_id = str(start_resp.get("job_id") or "").strip()
        if not job_id:
            raise ServerHttpError(
                f"Server did not return a job_id for {start_path}",
                status_code=500,
                body=json.dumps(start_resp),
            )

        if feedback is not None and hasattr(feedback, "pushInfo"):
            feedback.pushInfo(f"Submitted GEHi job {job_id}")

        last_logged: str = ""
        interval = max(0.01, float(poll_interval))

        while True:
            if feedback is not None and feedback.isCanceled():
                self._cancel_job_best_effort(job_id)
                raise RuntimeError("Canceled by user")

            raw = self.get_json(f"/api/jobs/{job_id}")
            snapshot = raw.get("job") if isinstance(raw.get("job"), dict) else raw

            progress = snapshot.get("last_progress")
            if isinstance(progress, dict) and feedback is not None:
                completed = progress.get("completed")
                total = progress.get("total")
                if (
                    isinstance(completed, (int, float))
                    and isinstance(total, (int, float))
                    and total > 0
                ):
                    pct = max(0.0, min(100.0, (float(completed) / float(total)) * 100.0))
                    if hasattr(feedback, "setProgress"):
                        feedback.setProgress(pct)

                phase = str(progress.get("phase") or "").strip()
                message = str(progress.get("message") or "").strip()
                log_line = message or phase
                if log_line and log_line != last_logged:
                    last_logged = log_line
                    if hasattr(feedback, "pushInfo"):
                        feedback.pushInfo(log_line)

            status = str(snapshot.get("status") or "").strip().lower()
            if status == "completed":
                if feedback is not None and hasattr(feedback, "setProgress"):
                    feedback.setProgress(100.0)
                result = snapshot.get("result")
                if isinstance(result, dict):
                    return result
                return {}

            if status in ("failed", "cancelled", "canceled"):
                err_msg = str(snapshot.get("error") or f"Job {job_id} {status}").strip()
                raise ServerHttpError(
                    err_msg,
                    status_code=500,
                    body=json.dumps(snapshot),
                )

            if feedback is not None and feedback.isCanceled():
                self._cancel_job_best_effort(job_id)
                raise RuntimeError("Canceled by user")

            time.sleep(interval)


def _to_json_value(value: Any) -> Any:
    """Converts Qt/QGIS attribute values into plain JSON-serializable Python types."""
    if value is None:
        return None
    if hasattr(value, "isNull"):
        try:
            if value.isNull():
                return None
        except Exception:
            pass
    if isinstance(value, bool):
        return value
    if isinstance(value, int):
        return value
    if isinstance(value, float):
        return value if math.isfinite(value) else None
    if isinstance(value, str):
        return value
    if hasattr(value, "toString"):
        try:
            return str(value.toString())
        except Exception:
            pass
    return str(value)


def extent_to_wgs84_bbox(
    extent: Any,
    src_crs: Any,
    transform_context: Any,
) -> tuple[float, float, float, float]:
    """Transforms a QGIS extent rectangle into a WGS84 `(west, south, east, north)` tuple."""
    if extent is None:
        raise ValueError("Extent must not be None")
    if hasattr(extent, "isEmpty") and extent.isEmpty():
        raise ValueError("Extent is empty")

    rect = extent
    if src_crs is not None and QgsCoordinateReferenceSystem is not None and QgsCoordinateTransform is not None:
        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        if src_crs.isValid() and src_crs != wgs84:
            xform = QgsCoordinateTransform(src_crs, wgs84, transform_context)
            rect = xform.transformBoundingBox(extent)

    west = float(rect.xMinimum())
    south = float(rect.yMinimum())
    east = float(rect.xMaximum())
    north = float(rect.yMaximum())

    if not all(math.isfinite(v) for v in (west, south, east, north)):
        raise ValueError("Transformed WGS84 extent contains non-finite coordinates")

    west = max(-180.0, min(180.0, west))
    east = max(-180.0, min(180.0, east))
    south = max(-90.0, min(90.0, south))
    north = max(-90.0, min(90.0, north))

    if west >= east or south >= north:
        raise ValueError(f"Invalid WGS84 bounding box: ({west}, {south}, {east}, {north})")

    return (west, south, east, north)


def source_to_inline_features(
    source: Any,
    id_field: str,
    transform_context: Any,
    feedback: Any = None,
) -> list[dict[str, Any]]:
    """Extracts features from a QGIS vector source into inline WGS84 GeoJSON feature dicts."""
    if source is None:
        return []

    xform = None
    src_crs = source.sourceCrs() if hasattr(source, "sourceCrs") else None
    if (
        src_crs is not None
        and QgsCoordinateReferenceSystem is not None
        and QgsCoordinateTransform is not None
    ):
        wgs84 = QgsCoordinateReferenceSystem("EPSG:4326")
        if src_crs.isValid() and src_crs != wgs84:
            xform = QgsCoordinateTransform(src_crs, wgs84, transform_context)

    field_names: list[str] = []
    if hasattr(source, "fields"):
        try:
            field_names = [f.name() for f in source.fields()]
        except Exception:
            field_names = []

    clean_id_field = (id_field or "").strip()
    features: list[dict[str, Any]] = []

    for feat in source.getFeatures():
        if feedback is not None and feedback.isCanceled():
            raise RuntimeError("Canceled by user")

        geom = feat.geometry()
        if geom is None or geom.isEmpty():
            continue

        if QgsGeometry is not None and isinstance(geom, QgsGeometry):
            geom_copy = QgsGeometry(geom)
        else:
            geom_copy = geom

        if xform is not None:
            geom_copy.transform(xform)

        geom_json_raw = geom_copy.asJson()
        if not geom_json_raw:
            continue
        geom_dict = json.loads(geom_json_raw)
        if not isinstance(geom_dict, dict):
            continue

        fid = feat.id()
        feat_id = f"feat_{fid}"
        if clean_id_field:
            try:
                raw_id = _to_json_value(feat[clean_id_field])
                if raw_id is not None and str(raw_id).strip():
                    feat_id = str(raw_id).strip()
            except Exception:
                pass

        props: dict[str, Any] = {}
        if field_names:
            for name in field_names:
                try:
                    props[name] = _to_json_value(feat[name])
                except Exception:
                    pass
        elif hasattr(feat, "attributes") and callable(feat.attributes):
            attrs = feat.attributes()
            if isinstance(attrs, dict):
                props = {str(k): _to_json_value(v) for k, v in attrs.items()}

        features.append(
            {
                "id": feat_id,
                "properties": props,
                "geometry": geom_dict,
            }
        )

    return features


def _format_select_flag(value: Any) -> str:
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, (int, float)):
        return "1" if value != 0 else "0"
    text = str(value).strip().lower()
    if text in ("1", "true", "yes"):
        return "1"
    return "0"


def write_catalog_csv(records: list[dict[str, Any]], out_csv: str) -> int:
    """Writes catalog records into a UTF-8 CSV file and returns the row count."""
    out_path = Path(out_csv)
    out_path.parent.mkdir(parents=True, exist_ok=True)

    rows_written = 0
    with out_path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.writer(handle)
        writer.writerow(CATALOG_CSV_COLUMNS)
        for rec in records:
            if not isinstance(rec, dict):
                continue
            month_raw = rec.get("month", "")
            month_str = (
                f"{int(month_raw):02d}"
                if isinstance(month_raw, int) or (isinstance(month_raw, str) and month_raw.isdigit())
                else str(month_raw)
            )
            cov_raw = rec.get("coverage_ratio", 0.0)
            cov_str = (
                f"{float(cov_raw):.4f}"
                if isinstance(cov_raw, (int, float)) and math.isfinite(float(cov_raw))
                else str(cov_raw)
            )
            writer.writerow(
                [
                    str(rec.get("feature_id", "")),
                    str(rec.get("source", "")),
                    str(rec.get("date", "")),
                    str(rec.get("year", "")),
                    month_str,
                    str(rec.get("provider_id", "")),
                    str(rec.get("provider_name", "")),
                    cov_str,
                    str(rec.get("exact_tiles", "")),
                    str(rec.get("total_tiles", "")),
                    str(rec.get("zoom", "")),
                    _format_select_flag(rec.get("select", False)),
                ]
            )
            rows_written += 1

    return rows_written


def _extract_year(rec: dict[str, Any]) -> int | None:
    raw_year = rec.get("year")
    if isinstance(raw_year, int):
        return raw_year
    if isinstance(raw_year, str) and raw_year.strip().isdigit():
        return int(raw_year.strip())
    date_str = str(rec.get("date", "")).strip()
    if len(date_str) >= 4 and date_str[:4].isdigit():
        return int(date_str[:4])
    return None


def write_coverage_matrix_csv(records: list[dict[str, Any]], out_matrix: str) -> int:
    """Writes a pivoted `feature_id x year` coverage matrix CSV and returns feature row count."""
    out_path = Path(out_matrix)
    out_path.parent.mkdir(parents=True, exist_ok=True)

    feature_order: list[str] = []
    seen_features: set[str] = set()
    years_set: set[int] = set()
    best_cells: dict[tuple[str, int], tuple[float, str]] = {}

    for rec in records:
        if not isinstance(rec, dict):
            continue
        fid = str(rec.get("feature_id", "")).strip()
        if not fid:
            continue
        if fid not in seen_features:
            seen_features.add(fid)
            feature_order.append(fid)

        year = _extract_year(rec)
        if year is None:
            continue
        years_set.add(year)

        date_str = str(rec.get("date", "")).strip()
        try:
            cov = float(rec.get("coverage_ratio", 0.0))
        except (TypeError, ValueError):
            cov = 0.0
        if not math.isfinite(cov):
            cov = 0.0

        key = (fid, year)
        prev = best_cells.get(key)
        if prev is None or cov > prev[0] or (cov == prev[0] and date_str > prev[1]):
            best_cells[key] = (cov, date_str)

    sorted_years = sorted(years_set)
    with out_path.open("w", encoding="utf-8", newline="") as handle:
        writer = csv.writer(handle)
        writer.writerow(["feature_id", *[str(y) for y in sorted_years]])
        for fid in feature_order:
            row = [fid]
            for year in sorted_years:
                cell = best_cells.get((fid, year))
                if cell is None:
                    row.append("")
                else:
                    cov_val, date_val = cell
                    pct = max(0.0, min(100.0, cov_val * 100.0))
                    row.append(f"{date_val} ({pct:.0f}%)")
            writer.writerow(row)

    return len(feature_order)


def _sanitize_token(raw: str, fallback: str) -> str:
    cleaned = _FILENAME_UNSAFE_RE.sub("_", str(raw or "").strip()).strip("._")
    return cleaned or fallback


def build_batch_tasks_for_features(
    features: list[dict[str, Any]],
    *,
    zoom: int,
    source: str,
    dates: list[str],
    out_dir: str,
    match_policy: str,
    fallback_levels: int,
    compression: str,
    overwrite: bool,
) -> list[dict[str, Any]]:
    """Builds `POST /api/jobs/batch` task payloads for every `(feature, date)` pair."""
    clean_dates: list[str] = []
    seen_dates: set[str] = set()
    for raw_date in dates:
        d = str(raw_date or "").strip()
        if d and d not in seen_dates:
            seen_dates.add(d)
            clean_dates.append(d)

    out_root = Path(out_dir)
    zoom_int = int(zoom)
    fallback_int = max(0, min(8, int(fallback_levels)))
    used_ids: set[str] = set()
    tasks: list[dict[str, Any]] = []

    for feat_idx, feat in enumerate(features):
        geom = feat.get("geometry")
        if not isinstance(geom, dict):
            continue
        safe_fid = _sanitize_token(str(feat.get("id", "")), f"feat_{feat_idx}")
        for date_str in clean_dates:
            safe_date = _sanitize_token(date_str, "latest")
            base_id = f"{safe_fid}_{safe_date}_z{zoom_int}"
            task_id = base_id
            suffix = 1
            while task_id in used_ids:
                suffix += 1
                task_id = f"{base_id}_{suffix}"
            used_ids.add(task_id)

            out_path = str(out_root / f"{task_id}.tif")
            tasks.append(
                {
                    "id": task_id,
                    "geojson": geom,
                    "zoom": zoom_int,
                    "out_path": out_path,
                    "source": source,
                    "date": date_str,
                    "match_policy": match_policy,
                    "fallback_levels": fallback_int,
                    "compression": compression,
                    "overwrite": bool(overwrite),
                }
            )

    return tasks
