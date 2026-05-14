from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
from typing import Any
import tomllib


@dataclass(frozen=True)
class ProxySlotConfig:
    proxy_url: str
    controller: str
    secret: str
    group: str
    allowed_nodes: tuple[str, ...]


@dataclass(frozen=True)
class DownloadGoogleEarthConfig:
    http_protocol: str
    metadata_parallelism: int
    tile_parallelism: int
    max_candidate_attempts: int
    timeout_seconds: int
    proxy_rotate_interval_seconds: int
    slot_order: tuple[str, ...]


@dataclass(frozen=True)
class StorageConfig:
    pack_soft_limit_mb: int
    segment_max_records: int
    segment_max_bytes_mb: int
    segment_flush_interval: int


@dataclass(frozen=True)
class ArchiveConfig:
    batch_size: int
    record_limit: int


@dataclass(frozen=True)
class ExportConfig:
    gpkg_quality: int
    tif_compress: str
    tif_jpeg_quality: int
    tif_predictor: int
    tif_zlevel: int
    jpg_quality: int
    jpg_optimize: bool
    jpg_progressive: bool


@dataclass(frozen=True)
class AppConfig:
    config_path: Path
    workspace_root: Path
    proto_source_dir: Path | None
    storage: StorageConfig
    archive: ArchiveConfig
    export: ExportConfig
    download_google_earth: DownloadGoogleEarthConfig
    proxies: dict[str, ProxySlotConfig]


def _merge_dict(dst: dict[str, Any], src: dict[str, Any]) -> dict[str, Any]:
    out = dict(dst)
    for key, value in src.items():
        if isinstance(value, dict) and isinstance(out.get(key), dict):
            out[key] = _merge_dict(out[key], value)
        else:
            out[key] = value
    return out


def _parse_env_value(text: str) -> Any:
    lowered = text.strip().lower()
    if lowered in {"true", "false"}:
        return lowered == "true"
    try:
        return json.loads(text)
    except Exception:
        return text


def _apply_env_overrides(raw: dict[str, Any], env: dict[str, str]) -> dict[str, Any]:
    out = dict(raw)
    for key, value in env.items():
        if not key.startswith("GEHI_"):
            continue
        path_bits = [bit.strip().lower() for bit in key[5:].split("__") if bit.strip()]
        if not path_bits:
            continue
        cursor = out
        for part in path_bits[:-1]:
            next_value = cursor.get(part)
            if not isinstance(next_value, dict):
                next_value = {}
            cursor[part] = dict(next_value)
            cursor = cursor[part]
        cursor[path_bits[-1]] = _parse_env_value(value)
    return out


def _resolve_path(base_dir: Path, value: str | None) -> Path | None:
    if value is None:
        return None
    text = str(value).strip()
    if not text:
        return None
    path = Path(text)
    if not path.is_absolute():
        path = (base_dir / path).resolve()
    return path


def load_config(path: Path, *, profile: str | None = None, env: dict[str, str] | None = None, workspace_override: Path | None = None) -> AppConfig:
    path = path.resolve()
    with path.open("rb") as fh:
        raw = tomllib.load(fh)
    config_dir = path.parent
    env_map = dict(os.environ if env is None else env)
    selected_profile = profile or str(raw.get("default_profile", "") or "").strip() or None
    profiles = raw.get("profiles", {})
    if selected_profile:
        profile_data = profiles.get(selected_profile)
        if not isinstance(profile_data, dict):
            raise KeyError(f"unknown profile: {selected_profile}")
        raw = _merge_dict(raw, profile_data)
    raw.pop("profiles", None)
    raw = _apply_env_overrides(raw, env_map)
    if workspace_override is not None:
        raw.setdefault("workspace", {})
        raw["workspace"]["root"] = str(workspace_override)

    workspace_root = _resolve_path(config_dir, str(raw["workspace"]["root"]))
    if workspace_root is None:
        raise ValueError("workspace.root is required")
    download = raw["download"]["google_earth"]
    proxies_raw = raw["proxy"]
    proxies: dict[str, ProxySlotConfig] = {}
    for name, slot_raw in proxies_raw.items():
        proxies[str(name)] = ProxySlotConfig(
            proxy_url=str(slot_raw.get("proxy_url", "")),
            controller=str(slot_raw.get("controller", "")),
            secret=str(slot_raw.get("secret", "")),
            group=str(slot_raw.get("group", "")),
            allowed_nodes=tuple(str(item) for item in slot_raw.get("allowed_nodes", [])),
        )
    export_raw = dict(raw["export"])
    return AppConfig(
        config_path=path,
        workspace_root=workspace_root,
        proto_source_dir=_resolve_path(config_dir, raw.get("proto", {}).get("source_dir")),
        storage=StorageConfig(
            pack_soft_limit_mb=int(raw["storage"]["pack_soft_limit_mb"]),
            segment_max_records=int(raw["storage"]["segment_max_records"]),
            segment_max_bytes_mb=int(raw["storage"]["segment_max_bytes_mb"]),
            segment_flush_interval=int(raw["storage"]["segment_flush_interval"]),
        ),
        archive=ArchiveConfig(
            batch_size=int(raw["archive"]["batch_size"]),
            record_limit=int(raw["archive"]["record_limit"]),
        ),
        export=ExportConfig(
            gpkg_quality=int(export_raw.get("gpkg_quality", export_raw.get("quality", 85))),
            tif_compress=str(export_raw.get("tif_compress", "jpeg")).lower(),
            tif_jpeg_quality=int(export_raw.get("tif_jpeg_quality", 75)),
            tif_predictor=int(export_raw.get("tif_predictor", 2)),
            tif_zlevel=int(export_raw.get("tif_zlevel", 6)),
            jpg_quality=int(export_raw.get("jpg_quality", 90)),
            jpg_optimize=bool(export_raw.get("jpg_optimize", True)),
            jpg_progressive=bool(export_raw.get("jpg_progressive", False)),
        ),
        download_google_earth=DownloadGoogleEarthConfig(
            http_protocol=str(download["http_protocol"]),
            metadata_parallelism=int(download["metadata_parallelism"]),
            tile_parallelism=int(download["tile_parallelism"]),
            max_candidate_attempts=int(download["max_candidate_attempts"]),
            timeout_seconds=int(download["timeout_seconds"]),
            proxy_rotate_interval_seconds=int(download["proxy_rotate_interval_seconds"]),
            slot_order=tuple(str(item) for item in download.get("slot_order", ["primary", "secondary"])),
        ),
        proxies=proxies,
    )
