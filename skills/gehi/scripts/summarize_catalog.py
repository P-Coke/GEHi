#!/usr/bin/env python3
"""Token-efficient summarizer for GEHi `dates`/`catalog` JSON and CSV outputs.

Accepts a file path or `-` (stdin) and auto-detects:
  1. `gehi dates --json` / `gehi catalog --json` envelope (or raw data dict)
  2. `catalog.csv` (`feature_id,source,date,...,coverage_ratio,...,select`)
  3. `coverage_matrix.csv` (`feature_id,2018,2019,...`)

Outputs a compact Markdown table by default (or structured JSON with `--json`)
so AI agents can inspect availability without burning context tokens on raw dumps.
"""

from __future__ import annotations

import argparse
import csv
import io
import json
import sys
from collections import defaultdict
from pathlib import Path
from typing import Any


def _safe_float(val: Any, default: float = 0.0) -> float:
    try:
        return float(val)
    except (TypeError, ValueError):
        return default


def _summarize_dates_json(payload: dict[str, Any], min_coverage: float, max_rows: int) -> dict[str, Any]:
    data = payload.get("data") if isinstance(payload.get("data"), dict) else payload
    assert isinstance(data, dict)

    rows: list[dict[str, Any]] = []
    source = str(data.get("source", "google"))
    zoom = data.get("zoom")

    if isinstance(data.get("records"), list) and data["records"]:
        for rec in data["records"]:
            if not isinstance(rec, dict):
                continue
            cov = rec.get("coverage_ratio")
            if cov is not None and _safe_float(cov) < min_coverage:
                continue
            rows.append(
                {
                    "source": rec.get("source", source),
                    "date": rec.get("date", ""),
                    "coverage": None if cov is None else round(_safe_float(cov), 4),
                    "tiles": rec.get("tile_count"),
                    "feature_id": rec.get("feature_id"),
                }
            )
    elif isinstance(data.get("timeline"), list) and data["timeline"]:
        for item in data["timeline"]:
            if not isinstance(item, dict):
                continue
            cov = item.get("coverage_ratio")
            if cov is not None and _safe_float(cov) < min_coverage:
                continue
            rows.append(
                {
                    "source": item.get("source", source),
                    "date": str(item.get("date", "")),
                    "coverage": None if cov is None else round(_safe_float(cov), 4),
                    "tiles": item.get("tile_count"),
                    "release_num": item.get("release_num"),
                }
            )
    elif isinstance(data.get("dates"), list) and data["dates"]:
        for d in data["dates"]:
            if not isinstance(d, dict):
                continue
            cov = _safe_float(d.get("coverage_ratio", 1.0))
            if cov < min_coverage:
                continue
            date_val = d.get("date") or d.get("release_date") or ""
            rows.append(
                {
                    "source": source,
                    "date": str(date_val),
                    "coverage": round(cov, 4),
                    "tiles": d.get("tile_count"),
                    "release_num": d.get("release_num"),
                }
            )
    elif isinstance(data.get("releases"), list) and data["releases"]:
        for rel in data["releases"]:
            if not isinstance(rel, dict):
                continue
            rows.append(
                {
                    "source": "wayback",
                    "date": str(rel.get("release_date", "")),
                    "coverage": None,
                    "release_num": rel.get("release_num"),
                }
            )
    elif isinstance(data.get("all_dates"), list) and data["all_dates"]:
        for dt in data["all_dates"]:
            rows.append({"source": source, "date": str(dt), "coverage": None})

    rows.sort(key=lambda r: (str(r.get("date", "")), _safe_float(r.get("coverage"), -1.0)), reverse=True)
    all_dates = sorted({str(r["date"]) for r in rows if r.get("date")})
    return {
        "kind": "dates_json",
        "source": source,
        "zoom": zoom,
        "total_matched": len(rows),
        "unique_dates": len(all_dates),
        "date_range": [all_dates[0], all_dates[-1]] if all_dates else [],
        "truncated": len(rows) > max_rows,
        "rows": rows[:max_rows],
    }


def _summarize_catalog_csv(text: str, min_coverage: float, max_rows: int) -> dict[str, Any]:
    reader = csv.DictReader(io.StringIO(text))
    by_feature: dict[str, dict[str, Any]] = {}
    total_rows = 0
    matched_rows = 0
    selected_rows = 0

    for row in reader:
        total_rows += 1
        cov = _safe_float(row.get("coverage_ratio", 0.0))
        if cov < min_coverage:
            continue
        matched_rows += 1
        is_sel = str(row.get("select", "0")).strip() in {"1", "true", "True", "yes"}
        if is_sel:
            selected_rows += 1

        fid = (row.get("feature_id") or "feature").strip()
        src = (row.get("source") or "google").strip()
        dt = (row.get("date") or "").strip()

        agg = by_feature.get(fid)
        if agg is None:
            agg = {
                "feature_id": fid,
                "records": 0,
                "selected": 0,
                "sources": set(),
                "min_date": dt,
                "max_date": dt,
                "best_coverage": cov,
                "best_date": dt,
            }
            by_feature[fid] = agg

        agg["records"] += 1
        if is_sel:
            agg["selected"] += 1
        agg["sources"].add(src)
        if dt and (not agg["min_date"] or dt < agg["min_date"]):
            agg["min_date"] = dt
        if dt and dt > agg["max_date"]:
            agg["max_date"] = dt
        if cov > agg["best_coverage"] or (cov == agg["best_coverage"] and dt > agg["best_date"]):
            agg["best_coverage"] = cov
            agg["best_date"] = dt

    features_out = []
    for fid in sorted(by_feature):
        agg = by_feature[fid]
        features_out.append(
            {
                "feature_id": fid,
                "records": agg["records"],
                "selected": agg["selected"],
                "sources": sorted(agg["sources"]),
                "date_range": f"{agg['min_date']}..{agg['max_date']}" if agg["min_date"] else "",
                "best_date": agg["best_date"],
                "best_coverage": round(agg["best_coverage"], 4),
            }
        )

    return {
        "kind": "catalog_csv",
        "total_rows": total_rows,
        "matched_rows": matched_rows,
        "selected_rows": selected_rows,
        "feature_count": len(features_out),
        "truncated": len(features_out) > max_rows,
        "features": features_out[:max_rows],
    }


def _summarize_matrix_csv(text: str, max_rows: int) -> dict[str, Any]:
    reader = csv.reader(io.StringIO(text))
    header = next(reader, [])
    years = [h.strip() for h in header[1:]]
    year_hits: dict[str, int] = defaultdict(int)
    rows_out: list[dict[str, Any]] = []
    total_features = 0

    for raw in reader:
        if not raw:
            continue
        total_features += 1
        fid = raw[0].strip()
        cells = [c.strip() for c in raw[1:]]
        covered_years = 0
        for y, c in zip(years, cells):
            if c:
                covered_years += 1
                year_hits[y] += 1
        if len(rows_out) < max_rows:
            rows_out.append(
                {
                    "feature_id": fid,
                    "covered_years": covered_years,
                    "total_years": len(years),
                    "latest_hit": next((c for c in reversed(cells) if c), ""),
                }
            )

    return {
        "kind": "coverage_matrix_csv",
        "feature_count": total_features,
        "years": years,
        "per_year_hits": {y: year_hits[y] for y in years},
        "truncated": total_features > max_rows,
        "features": rows_out,
    }


def summarize_text(text: str, *, min_coverage: float = 0.0, max_rows: int = 20) -> dict[str, Any]:
    stripped = text.lstrip()
    if stripped.startswith("{"):
        parsed = json.loads(stripped)
        if not isinstance(parsed, dict):
            raise ValueError("Expected JSON object from GEHi CLI output")
        if parsed.get("ok") is False:
            return {"kind": "error_envelope", "error": parsed.get("error")}
        return _summarize_dates_json(parsed, min_coverage=min_coverage, max_rows=max_rows)

    first_line = next((ln.strip() for ln in text.splitlines() if ln.strip()), "")
    headers = [h.strip() for h in next(csv.reader([first_line]), [])]
    if "feature_id" in headers and "coverage_ratio" in headers:
        return _summarize_catalog_csv(text, min_coverage=min_coverage, max_rows=max_rows)
    if headers and headers[0] == "feature_id":
        return _summarize_matrix_csv(text, max_rows=max_rows)
    raise ValueError(f"Unrecognized GEHi input format (header={headers[:5]})")


def render_markdown(summary: dict[str, Any]) -> str:
    kind = summary["kind"]
    if kind == "error_envelope":
        err = summary.get("error") or {}
        return f"Error [{err.get('code', 'UNKNOWN')}]: {err.get('message', '')}\nHint: {err.get('hint', '')}"

    if kind == "dates_json":
        rng = " .. ".join(summary["date_range"]) if summary["date_range"] else "none"
        lines = [
            f"### GEHi Dates Summary (source={summary['source']}, zoom={summary['zoom']}, "
            f"matched={summary['total_matched']}, unique_dates={summary['unique_dates']}, range={rng})",
            "",
            "| Date | Source | Coverage | Tiles |",
            "| :--- | :--- | ---: | ---: |",
        ]
        for r in summary["rows"]:
            cov = f"{r['coverage'] * 100:.1f}%" if r.get("coverage") is not None else "n/a"
            tiles = str(r["tiles"]) if r.get("tiles") is not None else "-"
            src_label = f"{r['source']} (r{r['release_num']})" if r.get("release_num") is not None else str(r["source"])
            lines.append(f"| {r['date']} | {src_label} | {cov} | {tiles} |")
        if summary["truncated"]:
            lines.append(f"\n*(showing top {len(summary['rows'])} of {summary['total_matched']} matched records)*")
        return "\n".join(lines)

    if kind == "catalog_csv":
        lines = [
            f"### GEHi Catalog Summary (features={summary['feature_count']}, "
            f"matched={summary['matched_rows']}/{summary['total_rows']}, selected={summary['selected_rows']})",
            "",
            "| Feature | Records | Selected | Sources | Date Range | Best Date (Cov) |",
            "| :--- | ---: | ---: | :--- | :--- | :--- |",
        ]
        for f in summary["features"]:
            best = f"{f['best_date']} ({f['best_coverage'] * 100:.1f}%)" if f["best_date"] else "-"
            lines.append(
                f"| {f['feature_id']} | {f['records']} | {f['selected']} | "
                f"{','.join(f['sources'])} | {f['date_range']} | {best} |"
            )
        if summary["truncated"]:
            lines.append(f"\n*(showing {len(summary['features'])} of {summary['feature_count']} features)*")
        return "\n".join(lines)

    if kind == "coverage_matrix_csv":
        year_summary = ", ".join(f"{y}:{summary['per_year_hits'][y]}" for y in summary["years"])
        lines = [
            f"### GEHi Coverage Matrix (features={summary['feature_count']}, years={len(summary['years'])})",
            f"Per-year hits: {year_summary}",
            "",
            "| Feature | Covered Years | Latest Hit |",
            "| :--- | ---: | :--- |",
        ]
        for f in summary["features"]:
            lines.append(f"| {f['feature_id']} | {f['covered_years']}/{f['total_years']} | {f['latest_hit']} |")
        if summary["truncated"]:
            lines.append(f"\n*(showing {len(summary['features'])} of {summary['feature_count']} features)*")
        return "\n".join(lines)

    return json.dumps(summary, ensure_ascii=False, indent=2)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Summarize GEHi dates JSON, catalog.csv, or coverage_matrix.csv.")
    parser.add_argument("input", help="Path to JSON/CSV file, or '-' for stdin.")
    parser.add_argument("--min-coverage", type=float, default=0.0, help="Filter records below coverage ratio (0..1).")
    parser.add_argument("--max-rows", type=int, default=20, help="Maximum table rows to emit (default: 20).")
    parser.add_argument("--json", action="store_true", dest="as_json", help="Emit compact JSON instead of Markdown.")
    args = parser.parse_args(argv)

    try:
        text = sys.stdin.read() if args.input == "-" else Path(args.input).read_text(encoding="utf-8")
        summary = summarize_text(text, min_coverage=args.min_coverage, max_rows=max(1, args.max_rows))
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}, ensure_ascii=False), file=sys.stderr)
        return 1

    if args.as_json:
        print(json.dumps(summary, ensure_ascii=False))
    else:
        print(render_markdown(summary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
