from __future__ import annotations

import argparse
from pathlib import Path

from .config import load_config
from .jsonio import read_jsonl
from .workspace import Workspace


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CONFIG = ROOT / "config" / "gehi.example.toml"


def _global_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG)
    parser.add_argument("--workspace", type=Path)
    parser.add_argument("--profile", default=None)
    return parser


def build_parser() -> argparse.ArgumentParser:
    global_parent = _global_parser()
    parser = argparse.ArgumentParser(prog="gehi", parents=[global_parent])
    sub = parser.add_subparsers(dest="command", required=True)

    samples = sub.add_parser("samples")
    samples_sub = samples.add_subparsers(dest="subcommand", required=True)
    samples_import = samples_sub.add_parser("import")
    samples_import.add_argument("--input", type=Path, required=True)
    samples_import.add_argument("--source-name", default="gehi")
    samples_import.add_argument("--limit", type=int, default=0)
    samples_import.add_argument("--dry-run", action="store_true")

    scan = sub.add_parser("scan")
    scan_sub = scan.add_subparsers(dest="subcommand", required=True)
    scan_run = scan_sub.add_parser("run")
    scan_run.add_argument("--run-name", default="scan_run")
    scan_run.add_argument("--proxy-slot", choices=["primary", "secondary"], default="primary")
    scan_run.add_argument("--strategy", choices=["point-set", "grid"], required=True)
    scan_run.add_argument("--points")
    scan_run.add_argument("--grid-rows", type=int, default=4)
    scan_run.add_argument("--grid-cols", type=int, default=4)
    scan_run.add_argument("--u-min", type=float, default=0.25)
    scan_run.add_argument("--u-max", type=float, default=0.75)
    scan_run.add_argument("--v-min", type=float, default=0.25)
    scan_run.add_argument("--v-max", type=float, default=0.75)
    scan_run.add_argument("--sample-id", action="append", dest="sample_ids")
    scan_run.add_argument("--min-zoom", type=int, default=13)
    scan_run.add_argument("--max-zoom", type=int, default=20)
    scan_run.add_argument("--min-date", default="1984/01/01")
    scan_run.add_argument("--max-date", default="2026/12/31")
    scan_run.add_argument("--year-start", type=int, default=1984)
    scan_run.add_argument("--year-end", type=int, default=2026)

    tasks = sub.add_parser("tasks")
    tasks_sub = tasks.add_subparsers(dest="subcommand", required=True)
    tasks_build = tasks_sub.add_parser("build")
    tasks_build.add_argument("--zoom", type=int, required=True)
    tasks_build.add_argument("--scan-run")
    tasks_build.add_argument("--min-points-hit", type=int, default=1)
    tasks_build.add_argument("--batch-id", type=int)
    tasks_split = tasks_sub.add_parser("split")
    tasks_split.add_argument("--zoom", type=int, required=True)
    tasks_split.add_argument("--batch-id", type=int, required=True)
    tasks_split.add_argument("--workers", type=int, default=2)
    tasks_split.add_argument("--bucket-mode", choices=["sample", "task"], default="sample")

    download = sub.add_parser("download")
    download_sub = download.add_subparsers(dest="subcommand", required=True)
    download_start = download_sub.add_parser("start")
    download_start.add_argument("--zoom", type=int, required=True)
    download_start.add_argument("--batch-id", type=int, required=True)
    download_start.add_argument("--workers", type=int, default=2)
    download_start.add_argument("--bucket-mode", choices=["sample", "task"], default="sample")
    download_start.add_argument("--proxy-slots", default="")

    archive = sub.add_parser("archive")
    archive_sub = archive.add_subparsers(dest="subcommand", required=True)
    archive_run = archive_sub.add_parser("run")
    archive_run.add_argument("--zoom", type=int, required=True)
    archive_run.add_argument("--batch-id", type=int, required=True)
    archive_run.add_argument("--batch-limit", type=int, default=0)
    archive_run.add_argument("--record-limit", type=int, default=0)

    export = sub.add_parser("export")
    export_sub = export.add_subparsers(dest="subcommand", required=True)
    export_gpkg = export_sub.add_parser("gpkg")
    export_gpkg.add_argument("--zooms", type=int, nargs="+", required=True)
    export_gpkg.add_argument("--sample-id", action="append", dest="sample_ids")
    export_gpkg.add_argument("--limit-samples", type=int, default=0)
    export_gpkg.add_argument("--limit-dates-per-sample", type=int, default=0)
    export_gpkg.add_argument("--replace", action="store_true")
    export_tif = export_sub.add_parser("tif")
    export_tif.add_argument("--zooms", type=int, nargs="+", required=True)
    export_tif.add_argument("--sample-id", action="append", dest="sample_ids")
    export_tif.add_argument("--limit-samples", type=int, default=0)
    export_tif.add_argument("--limit-dates-per-sample", type=int, default=0)
    export_tif.add_argument("--replace", action="store_true")
    export_tif.add_argument("--compress", choices=["jpeg", "lzw", "deflate", "none"])
    export_tif.add_argument("--jpeg-quality", type=int)
    export_tif.add_argument("--predictor", type=int)
    export_tif.add_argument("--zlevel", type=int)
    export_jpg = export_sub.add_parser("jpg")
    export_jpg.add_argument("--zooms", type=int, nargs="+", required=True)
    export_jpg.add_argument("--sample-id", action="append", dest="sample_ids")
    export_jpg.add_argument("--limit-samples", type=int, default=0)
    export_jpg.add_argument("--limit-dates-per-sample", type=int, default=0)
    export_jpg.add_argument("--replace", action="store_true")
    export_jpg.add_argument("--quality", type=int)
    export_jpg.add_argument("--optimize", action=argparse.BooleanOptionalAction, default=None)
    export_jpg.add_argument("--progressive", action=argparse.BooleanOptionalAction, default=None)

    run = sub.add_parser("run")
    run_sub = run.add_subparsers(dest="subcommand", required=True)
    run_batch = run_sub.add_parser("batch")
    run_batch.add_argument("--zoom", type=int, required=True)
    run_batch.add_argument("--scan-run")
    run_batch.add_argument("--min-points-hit", type=int, default=1)
    run_batch.add_argument("--workers", type=int, default=2)
    run_batch.add_argument("--bucket-mode", choices=["sample", "task"], default="sample")
    run_batch.add_argument("--proxy-slots", default="")
    run_batch.add_argument("--export-gpkg", action="store_true")

    status = sub.add_parser("status")
    status.add_argument("--zoom", type=int)
    status.add_argument("--batch-id", type=int)
    status.add_argument("--recent-minutes", type=int, default=10)

    resume = sub.add_parser("resume")
    resume.add_argument("--zoom", type=int)
    resume.add_argument("--batch-id", type=int)
    resume.add_argument("--workers", type=int, default=2)
    resume.add_argument("--bucket-mode", choices=["sample", "task"], default="sample")
    resume.add_argument("--export-gpkg", action="store_true")

    doctor = sub.add_parser("doctor")
    doctor.add_argument("--zoom", type=int)
    doctor.add_argument("--batch-id", type=int)

    retry_failed = sub.add_parser("retry-failed")
    retry_failed.add_argument("--zoom", type=int)
    retry_failed.add_argument("--batch-id", type=int)

    cleanup = sub.add_parser("cleanup")
    cleanup.add_argument("--execute", action="store_true")

    migrate = sub.add_parser("migrate")
    migrate_sub = migrate.add_subparsers(dest="subcommand", required=True)
    migrate_scan = migrate_sub.add_parser("scan-runs")
    migrate_scan.add_argument("--source-root", type=Path, required=True)
    migrate_scan.add_argument("--dry-run", action="store_true")
    migrate_formal = migrate_sub.add_parser("formal")
    migrate_formal.add_argument("--source-packs", type=Path, required=True)
    migrate_formal.add_argument("--source-catalog", type=Path, required=True)
    migrate_formal.add_argument("--dry-run", action="store_true")
    migrate_outputs = migrate_sub.add_parser("outputs")
    migrate_outputs.add_argument("--source-root", type=Path, required=True)
    migrate_outputs.add_argument("--dry-run", action="store_true")
    return parser


def _load_runtime(args) -> tuple:
    config = load_config(args.config, profile=args.profile, workspace_override=args.workspace)
    workspace = Workspace(config.workspace_root)
    workspace.ensure_layout()
    return config, workspace


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    config, workspace = _load_runtime(args)

    if args.command == "samples" and args.subcommand == "import":
        from .samples import import_samples

        result = import_samples(workspace, input_path=args.input, source_name=args.source_name, limit=args.limit, dry_run=args.dry_run)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "scan" and args.subcommand == "run":
        from .scan import build_grid_points, parse_points_spec, run_scan

        if args.strategy == "point-set":
            if not args.points:
                raise SystemExit("--points is required for point-set")
            relative_points = parse_points_spec(args.points)
        else:
            relative_points = build_grid_points(
                rows=args.grid_rows,
                cols=args.grid_cols,
                u_min=args.u_min,
                u_max=args.u_max,
                v_min=args.v_min,
                v_max=args.v_max,
            )
        result = run_scan(
            config,
            workspace,
            run_name=args.run_name,
            proxy_slot_name=args.proxy_slot,
            relative_points=relative_points,
            sample_ids=args.sample_ids,
            min_zoom=args.min_zoom,
            max_zoom=args.max_zoom,
            min_date=args.min_date,
            max_date=args.max_date,
            year_start=args.year_start,
            year_end=args.year_end,
        )
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "tasks" and args.subcommand == "build":
        from .tasks import build_tasks

        result = build_tasks(workspace, zoom=args.zoom, scan_run=args.scan_run, min_points_hit=args.min_points_hit, batch_id=args.batch_id)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "tasks" and args.subcommand == "split":
        from .tasks import split_batch

        result = split_batch(workspace, zoom=args.zoom, batch_id=args.batch_id, workers=args.workers, bucket_mode=args.bucket_mode)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "download" and args.subcommand == "start":
        from .download.worker import run_download_batch

        proxy_slots = [slot.strip() for slot in args.proxy_slots.split(",") if slot.strip()] or None
        result = run_download_batch(config, workspace, zoom=args.zoom, batch_id=args.batch_id, workers=args.workers, bucket_mode=args.bucket_mode, proxy_slots=proxy_slots)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "archive" and args.subcommand == "run":
        from .archive import run_archive

        result = run_archive(config, workspace, zoom=args.zoom, batch_id=args.batch_id, batch_limit=args.batch_limit or None, record_limit=args.record_limit or None)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "export" and args.subcommand == "gpkg":
        from .export import export_geopackages

        exports = export_geopackages(
            config,
            workspace,
            zooms=args.zooms,
            sample_ids=args.sample_ids,
            limit_samples=args.limit_samples,
            limit_dates_per_sample=args.limit_dates_per_sample,
            replace=args.replace,
        )
        print(f"exported_samples={len(exports)}")
        return 0

    if args.command == "export" and args.subcommand == "tif":
        from .export import export_geotiffs

        exports = export_geotiffs(
            config,
            workspace,
            zooms=args.zooms,
            sample_ids=args.sample_ids,
            limit_samples=args.limit_samples,
            limit_dates_per_sample=args.limit_dates_per_sample,
            replace=args.replace,
            compress=args.compress,
            jpeg_quality=args.jpeg_quality,
            predictor=args.predictor,
            zlevel=args.zlevel,
        )
        print(f"exported_samples={len(exports)}")
        return 0

    if args.command == "export" and args.subcommand == "jpg":
        from .export import export_jpegs

        exports = export_jpegs(
            config,
            workspace,
            zooms=args.zooms,
            sample_ids=args.sample_ids,
            limit_samples=args.limit_samples,
            limit_dates_per_sample=args.limit_dates_per_sample,
            replace=args.replace,
            quality=args.quality,
            optimize=args.optimize,
            progressive=args.progressive,
        )
        print(f"exported_samples={len(exports)}")
        return 0

    if args.command == "run" and args.subcommand == "batch":
        from .archive import run_archive
        from .download.worker import run_download_batch
        from .export import export_geopackages
        from .tasks import build_tasks, split_batch

        batch = build_tasks(workspace, zoom=args.zoom, scan_run=args.scan_run, min_points_hit=args.min_points_hit)
        split_batch(workspace, zoom=args.zoom, batch_id=int(batch["batch_id"]), workers=args.workers, bucket_mode=args.bucket_mode)
        proxy_slots = [slot.strip() for slot in args.proxy_slots.split(",") if slot.strip()] or None
        download_result = run_download_batch(config, workspace, zoom=args.zoom, batch_id=int(batch["batch_id"]), workers=args.workers, bucket_mode=args.bucket_mode, proxy_slots=proxy_slots)
        archive_result = run_archive(config, workspace, zoom=args.zoom, batch_id=int(batch["batch_id"]))
        print(f"batch_id={batch['batch_id']}")
        print(f"done_tasks={download_result['done_tasks']}")
        print(f"failed_tasks={download_result['failed_tasks']}")
        print(f"objects_archived={archive_result['objects_archived']}")
        if args.export_gpkg:
            sample_ids = sorted({str(row['sample_id']) for row in read_jsonl(workspace.batch_tasks_path(args.zoom, int(batch['batch_id'])))})
            exports = export_geopackages(config, workspace, zooms=[args.zoom], sample_ids=sample_ids)
            print(f"exported_samples={len(exports)}")
        return 0

    if args.command == "status":
        from .ops import status_summary

        summary = status_summary(workspace, zoom=args.zoom, batch_id=args.batch_id, recent_minutes=args.recent_minutes)
        print(f"zoom={summary['zoom']}")
        print(f"batch_id={summary['batch_id']}")
        print(f"phase={summary['phase']}")
        print(f"tasks_total={summary['tasks_total']}")
        print(f"done_tasks={summary['done_tasks']}")
        print(f"failed_tasks={summary['failed_tasks']}")
        print(f"pending_tasks={summary['pending_tasks']}")
        print(f"recent_download_mbps={summary['recent_download_mbps']}")
        print(f"segment_bytes={summary['segment_bytes']}")
        print(f"segment_manifest_count={summary['segment_manifest_count']}")
        print(f"safe_to_archive={summary['safe_to_archive']}")
        for worker in summary["workers"]:
            print(
                f"worker={worker.get('worker_id','?')} state={worker.get('state','unknown')} "
                f"done={worker.get('done_count',0)} failed={worker.get('failed_count',0)} "
                f"bytes={worker.get('downloaded_bytes',0)} proxy={worker.get('proxy_slot','')}"
            )
        return 0

    if args.command == "resume":
        from .ops import resume_batch

        result = resume_batch(config, workspace, zoom=args.zoom, batch_id=args.batch_id, workers=args.workers, bucket_mode=args.bucket_mode, export_after=args.export_gpkg)
        print(f"zoom={result['zoom']}")
        print(f"batch_id={result['batch_id']}")
        return 0

    if args.command == "doctor":
        from .ops import doctor_summary

        result = doctor_summary(config, workspace, zoom=args.zoom, batch_id=args.batch_id)
        print(f"issues={len(result['issues'])}")
        print(f"warnings={len(result['warnings'])}")
        for issue in result["issues"]:
            print(f"issue={issue}")
        for warning in result["warnings"]:
            print(f"warning={warning}")
        return 0

    if args.command == "retry-failed":
        from .ops import create_retry_batch

        result = create_retry_batch(workspace, zoom=args.zoom, batch_id=args.batch_id)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "cleanup":
        from .ops import cleanup_workspace

        result = cleanup_workspace(workspace, execute=args.execute)
        print(f"quarantine_root={result['quarantine_root']}")
        print(f"items={len(result['items'])}")
        return 0

    if args.command == "migrate" and args.subcommand == "scan-runs":
        from .migrate import migrate_scan_runs

        result = migrate_scan_runs(workspace, source_root=args.source_root, dry_run=args.dry_run)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "migrate" and args.subcommand == "formal":
        from .migrate import migrate_formal

        result = migrate_formal(workspace, source_packs=args.source_packs, source_catalog=args.source_catalog, dry_run=args.dry_run)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    if args.command == "migrate" and args.subcommand == "outputs":
        from .migrate import migrate_outputs

        result = migrate_outputs(workspace, source_root=args.source_root, dry_run=args.dry_run)
        for key, value in result.items():
            print(f"{key}={value}")
        return 0

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
