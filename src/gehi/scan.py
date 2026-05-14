from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime
import json
from pathlib import Path
import time

from .config import AppConfig
from .google_earth import GoogleEarthScanProvider
from .jsonio import utc_now_text, write_json
from .samples import load_samples
from .workspace import Workspace


DATE_FMT = "%Y/%m/%d"


@dataclass(frozen=True)
class RelativePoint:
    index: int
    name: str
    rel_x: float
    rel_y: float


def _clamp01(value: float) -> float:
    return max(0.0, min(1.0, value))


def parse_points_spec(points_spec: str) -> list[RelativePoint]:
    points: list[RelativePoint] = []
    raw_parts = [part.strip() for part in (points_spec or "").split(";") if part.strip()]
    for idx, part in enumerate(raw_parts, start=1):
        name = f"p{idx}"
        coords_text = part
        if "=" in part:
            maybe_name, maybe_coords = part.split("=", 1)
            if maybe_name.strip():
                name = maybe_name.strip()
            coords_text = maybe_coords.strip()
        pieces = [piece.strip() for piece in coords_text.split(",")]
        if len(pieces) != 2:
            raise ValueError(f"invalid point spec: {part}")
        points.append(RelativePoint(index=idx, name=name, rel_x=_clamp01(float(pieces[0])), rel_y=_clamp01(float(pieces[1]))))
    if not points:
        raise ValueError("no scan points were parsed")
    return points


def build_grid_points(*, rows: int, cols: int, u_min: float, u_max: float, v_min: float, v_max: float) -> list[RelativePoint]:
    rows = max(1, int(rows))
    cols = max(1, int(cols))
    u_min = _clamp01(u_min)
    u_max = _clamp01(u_max)
    v_min = _clamp01(v_min)
    v_max = _clamp01(v_max)
    if u_max < u_min:
        u_min, u_max = u_max, u_min
    if v_max < v_min:
        v_min, v_max = v_max, v_min
    points: list[RelativePoint] = []
    index = 1
    for row in range(rows):
        rel_y = v_min if rows == 1 else v_min + (v_max - v_min) * (row / (rows - 1))
        for col in range(cols):
            rel_x = u_min if cols == 1 else u_min + (u_max - u_min) * (col / (cols - 1))
            points.append(RelativePoint(index=index, name=f"r{row + 1}c{col + 1}", rel_x=rel_x, rel_y=rel_y))
            index += 1
    return points


def _feature_relative_points(feature: dict, relative_points: list[RelativePoint]) -> list[tuple[RelativePoint, float, float]]:
    bbox = feature["bbox"]
    min_lat = float(bbox["min_lat"])
    min_lon = float(bbox["min_lon"])
    max_lat = float(bbox["max_lat"])
    max_lon = float(bbox["max_lon"])
    lat_span = max_lat - min_lat
    lon_span = max_lon - min_lon
    return [
        (
            point,
            min_lat + lat_span * point.rel_y,
            min_lon + lon_span * point.rel_x,
        )
        for point in relative_points
    ]


def run_scan(
    config: AppConfig,
    workspace: Workspace,
    *,
    run_name: str,
    proxy_slot_name: str,
    relative_points: list[RelativePoint],
    sample_ids: list[str] | None,
    min_zoom: int,
    max_zoom: int,
    min_date: str,
    max_date: str,
    year_start: int,
    year_end: int,
) -> dict[str, str | int]:
    workspace.ensure_layout()
    features = load_samples(workspace, sample_ids)
    if not features:
        raise RuntimeError("no samples found")
    proxy_slot = config.proxies["primary"] if proxy_slot_name == "primary" else config.proxies["secondary"]
    scanner = GoogleEarthScanProvider(config, proxy_slot)
    min_date_obj = datetime.strptime(min_date, DATE_FMT).date()
    max_date_obj = datetime.strptime(max_date, DATE_FMT).date()
    stamp = datetime.now().strftime("%Y%m%d_%H%M%S")
    export_dir = workspace.paths.scan_runs_dir / f"{run_name}_{stamp}"
    export_dir.mkdir(parents=True, exist_ok=True)
    info_path = export_dir / "info_records.jsonl"
    candidate_path = export_dir / "scan_candidates.jsonl"
    point_path = export_dir / "scan_points.jsonl"
    summary_path = export_dir / "scan_summary.json"
    progress_path = export_dir / "scan_progress.json"
    years = list(range(year_start, year_end + 1))
    zooms = list(range(13, 21))
    loose_samples: dict[tuple[int, int], set[str]] = {(year, zoom): set() for year in years for zoom in zooms}
    strict_samples: dict[tuple[int, int], set[str]] = {(year, zoom): set() for year in years for zoom in zooms}
    total_info_records = 0
    total_candidates = 0
    write_json(
        progress_path,
        {
            "run_name": run_name,
            "phase": "starting",
            "feature_index": 0,
            "feature_total": len(features),
            "sample_id": "",
            "point_index": 0,
            "point_total": len(relative_points),
            "total_info_records": 0,
            "total_candidates": 0,
            "updated_at": utc_now_text(),
        },
    )
    with point_path.open("w", encoding="utf-8") as points_fh, info_path.open("w", encoding="utf-8") as info_fh, candidate_path.open("w", encoding="utf-8") as candidates_fh:
        for feature_idx, feature in enumerate(features, start=1):
            mapped_points = _feature_relative_points(feature, relative_points)
            per_sample_date_zoom_hits: dict[tuple[str, int], set[int]] = {}
            for rel_point, lat, lon in mapped_points:
                write_json(
                    progress_path,
                    {
                        "run_name": run_name,
                        "phase": "scanning_point",
                        "feature_index": feature_idx,
                        "feature_total": len(features),
                        "sample_id": feature["sample_id"],
                        "point_index": rel_point.index,
                        "point_total": len(mapped_points),
                        "latitude": lat,
                        "longitude": lon,
                        "total_info_records": total_info_records,
                        "total_candidates": total_candidates,
                        "updated_at": utc_now_text(),
                    },
                )
                points_fh.write(
                    json.dumps(
                        {
                            "sample_id": feature["sample_id"],
                            "group_name": feature["group_name"],
                            "point_index": rel_point.index,
                            "point_name": rel_point.name,
                            "rel_x": rel_point.rel_x,
                            "rel_y": rel_point.rel_y,
                            "latitude": lat,
                            "longitude": lon,
                        },
                        ensure_ascii=False,
                    )
                    + "\n"
                )
                points_fh.flush()
                point_ok = False
                point_dates_by_zoom: dict[int, dict[str, int]] = {}
                for attempt in range(1, 4):
                    try:
                        point_date_max = scanner.scan_point_dates(
                            lat=lat,
                            lon=lon,
                            min_zoom=min_zoom,
                            max_zoom=max_zoom,
                            min_date=min_date_obj,
                            max_date=max_date_obj,
                        )
                        for imagery_date, observed_zoom in point_date_max.items():
                            for zoom in range(min_zoom, observed_zoom + 1):
                                point_dates_by_zoom.setdefault(zoom, {})[imagery_date] = observed_zoom
                        point_ok = True
                        break
                    except Exception:
                        scanner = GoogleEarthScanProvider(config, proxy_slot)
                        time.sleep(0.3 * attempt)
                if not point_ok:
                    continue
                for zoom, dates_map in point_dates_by_zoom.items():
                    for imagery_date, observed_zoom in sorted(dates_map.items()):
                        total_info_records += 1
                        info_fh.write(
                            json.dumps(
                                {
                                    "sample_id": feature["sample_id"],
                                    "group_name": feature["group_name"],
                                    "point_index": rel_point.index,
                                    "zoom": zoom,
                                    "imagery_date": imagery_date,
                                    "max_observed_zoom": observed_zoom,
                                },
                                ensure_ascii=False,
                            )
                            + "\n"
                        )
                        info_fh.flush()
                        year = int(imagery_date[:4])
                        if year_start <= year <= year_end and 13 <= zoom <= 20:
                            loose_samples[(year, zoom)].add(str(feature["sample_id"]))
                        per_sample_date_zoom_hits.setdefault((imagery_date, zoom), set()).add(rel_point.index)
            point_total = len(mapped_points)
            for (imagery_date, zoom), hit_points in sorted(per_sample_date_zoom_hits.items()):
                total_candidates += 1
                year = int(imagery_date[:4])
                candidates_fh.write(
                    json.dumps(
                        {
                            "sample_id": feature["sample_id"],
                            "group_name": feature["group_name"],
                            "imagery_date": imagery_date,
                            "zoom": zoom,
                            "points_hit": len(hit_points),
                            "point_total": point_total,
                        },
                        ensure_ascii=False,
                    )
                    + "\n"
                )
                candidates_fh.flush()
                if year_start <= year <= year_end and 13 <= zoom <= 20 and len(hit_points) >= point_total:
                    strict_samples[(year, zoom)].add(str(feature["sample_id"]))
    def _write_table(path: Path, values: dict[tuple[int, int], set[str]]) -> None:
        headers = ["year"] + [f"z{zoom}" for zoom in zooms]
        lines = [",".join(headers)]
        for year in years:
            lines.append(",".join([str(year)] + [str(len(values[(year, zoom)])) for zoom in zooms]))
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")

    loose_csv = export_dir / f"coverage_loose_{year_start}_{year_end}.csv"
    strict_csv = export_dir / f"coverage_strict_{year_start}_{year_end}.csv"
    _write_table(loose_csv, loose_samples)
    _write_table(strict_csv, strict_samples)
    write_json(
        summary_path,
        {
            "run_name": run_name,
            "features": len(features),
            "scan_points_per_feature": len(relative_points),
            "min_zoom": min_zoom,
            "max_zoom": max_zoom,
            "min_date": min_date,
            "max_date": max_date,
            "total_info_records": total_info_records,
            "total_candidates": total_candidates,
            "loose_csv": str(loose_csv),
            "strict_csv": str(strict_csv),
            "updated_at": utc_now_text(),
        },
    )
    write_json(
        progress_path,
        {
            "run_name": run_name,
            "phase": "completed",
            "feature_index": len(features),
            "feature_total": len(features),
            "point_index": len(relative_points),
            "point_total": len(relative_points),
            "total_info_records": total_info_records,
            "total_candidates": total_candidates,
            "updated_at": utc_now_text(),
        },
    )
    return {
        "run_dir": str(export_dir),
        "features": len(features),
        "scan_points_per_feature": len(relative_points),
        "total_info_records": total_info_records,
        "total_candidates": total_candidates,
        "loose_csv": str(loose_csv),
        "strict_csv": str(strict_csv),
    }
