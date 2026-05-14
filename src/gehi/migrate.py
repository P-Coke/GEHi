from __future__ import annotations

import shutil
from pathlib import Path

from .workspace import Workspace


def _copy_tree(src: Path, dst: Path, *, dry_run: bool) -> dict[str, str]:
    if not src.exists():
        raise FileNotFoundError(src)
    if not dry_run:
        if dst.exists():
            shutil.rmtree(dst)
        shutil.copytree(src, dst)
    return {"source": str(src), "target": str(dst)}


def migrate_scan_runs(workspace: Workspace, *, source_root: Path, dry_run: bool) -> dict[str, str]:
    return _copy_tree(source_root, workspace.paths.scan_runs_dir, dry_run=dry_run)


def migrate_formal(workspace: Workspace, *, source_packs: Path, source_catalog: Path, dry_run: bool) -> dict[str, str]:
    result = {"packs_source": str(source_packs), "catalog_source": str(source_catalog)}
    if not dry_run:
        if workspace.paths.packs_dir.exists():
            shutil.rmtree(workspace.paths.packs_dir)
        shutil.copytree(source_packs, workspace.paths.packs_dir)
        workspace.paths.catalog_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source_catalog, workspace.paths.catalog_db_path)
    result["packs_target"] = str(workspace.paths.packs_dir)
    result["catalog_target"] = str(workspace.paths.catalog_db_path)
    return result


def migrate_outputs(workspace: Workspace, *, source_root: Path, dry_run: bool) -> dict[str, str]:
    return _copy_tree(source_root, workspace.paths.output_dir / "sample_geopackages", dry_run=dry_run)
