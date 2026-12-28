#!/usr/bin/env python3
"""Zero-dependency CLI packager for the GEHi QGIS plugin and custom XML repository.

Validates `qgis/gehi_qgis/metadata.txt`, builds a clean `dist/gehi_qgis-<version>.zip`
archive excluding bytecode and cache directories, computes SHA-256, and optionally writes
a standard QGIS plugin repository `plugins.xml` file.
"""

from __future__ import annotations

import argparse
import configparser
import hashlib
import xml.etree.ElementTree as ET
import zipfile
from datetime import datetime, timezone
from pathlib import Path

REQUIRED_METADATA_KEYS: tuple[str, ...] = (
    "name",
    "version",
    "qgisMinimumVersion",
    "supportsQt6",
    "description",
)

EXCLUDED_DIR_NAMES: frozenset[str] = frozenset(
    {
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".git",
    }
)

EXCLUDED_FILE_NAMES: frozenset[str] = frozenset(
    {
        ".DS_Store",
        "Thumbs.db",
    }
)

EXCLUDED_SUFFIXES: frozenset[str] = frozenset(
    {
        ".pyc",
        ".pyo",
    }
)


def parse_metadata_txt(path: str | Path) -> dict[str, str]:
    """Parses and validates a QGIS plugin `metadata.txt` file."""
    meta_path = Path(path)
    if not meta_path.is_file():
        raise FileNotFoundError(f"metadata.txt not found: {meta_path}")

    parser = configparser.ConfigParser(interpolation=None)
    parser.optionxform = str  # type: ignore[assignment]
    with meta_path.open("r", encoding="utf-8") as handle:
        parser.read_file(handle)

    if not parser.has_section("general"):
        raise ValueError(f"Missing [general] section in {meta_path}")

    meta: dict[str, str] = {
        key: value.strip() for key, value in parser.items("general")
    }

    missing = [key for key in REQUIRED_METADATA_KEYS if not meta.get(key)]
    if missing:
        raise ValueError(
            f"Missing required metadata.txt field(s): {', '.join(missing)}"
        )

    supports_qt6 = meta.get("supportsQt6", "").strip().lower()
    if supports_qt6 != "true":
        raise ValueError(
            f"Expected supportsQt6=True in {meta_path}, got {meta.get('supportsQt6')!r}"
        )

    return meta


def _is_excluded(rel_path: Path) -> bool:
    for part in rel_path.parts[:-1]:
        if part in EXCLUDED_DIR_NAMES:
            return True
    name = rel_path.name
    if name in EXCLUDED_DIR_NAMES or name in EXCLUDED_FILE_NAMES:
        return True
    if rel_path.suffix.lower() in EXCLUDED_SUFFIXES:
        return True
    return False


def compute_sha256(path: str | Path) -> str:
    """Computes the lowercase hex SHA-256 digest of a file."""
    file_path = Path(path)
    digest = hashlib.sha256()
    with file_path.open("rb") as handle:
        while True:
            chunk = handle.read(65536)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def package_plugin_zip(
    plugin_dir: str | Path,
    out_dir: str | Path,
    *,
    bundle_binary: str | Path | None = None,
    platform_tag: str = "",
) -> tuple[Path, str]:
    """Packages `plugin_dir` into a release ZIP and returns `(zip_path, sha256)`.

    When `bundle_binary` is provided, embeds it at `<plugin_name>/bin/<binary_name>`
    (preserving Unix `0o755` executable mode in ZIP metadata for macOS/Linux binaries)
    and names the archive `<plugin_name>-<version>-<platform_tag>.zip`.
    """
    src_dir = Path(plugin_dir).resolve()
    if not src_dir.is_dir():
        raise FileNotFoundError(f"Plugin directory not found: {src_dir}")

    meta = parse_metadata_txt(src_dir / "metadata.txt")
    version = meta["version"]
    root_name = src_dir.name

    bin_path: Path | None = None
    if bundle_binary is not None:
        bin_path = Path(bundle_binary).resolve()
        if not bin_path.is_file():
            raise FileNotFoundError(f"Bundled CLI binary not found: {bin_path}")

    dest_dir = Path(out_dir)
    dest_dir.mkdir(parents=True, exist_ok=True)
    clean_tag = platform_tag.strip().strip("-")
    if clean_tag:
        zip_name = f"{root_name}-{version}-{clean_tag}.zip"
    elif bin_path is not None:
        zip_name = f"{root_name}-{version}-bundle.zip"
    else:
        zip_name = f"{root_name}-{version}.zip"
    zip_path = dest_dir / zip_name

    files_to_pack: list[tuple[Path, str]] = []
    for candidate in sorted(src_dir.rglob("*")):
        if not candidate.is_file():
            continue
        rel = candidate.relative_to(src_dir)
        if _is_excluded(rel):
            continue
        arcname = f"{root_name}/{rel.as_posix()}"
        files_to_pack.append((candidate, arcname))

    with zipfile.ZipFile(zip_path, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        for file_path, arcname in files_to_pack:
            zf.write(file_path, arcname=arcname)
        if bin_path is not None:
            arcname = f"{root_name}/bin/{bin_path.name}"
            zi = zipfile.ZipInfo(arcname)
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.date_time = datetime.now(timezone.utc).timetuple()[:6]
            if not bin_path.name.lower().endswith(".exe"):
                zi.create_system = 3  # Unix
                zi.external_attr = 0o100755 << 16
            zf.writestr(zi, bin_path.read_bytes())

    return zip_path, compute_sha256(zip_path)


def _xml_bool(raw: str | None, default: bool) -> str:
    if raw is None or not raw.strip():
        return "True" if default else "False"
    return "True" if raw.strip().lower() in ("true", "yes", "1") else "False"


def generate_plugins_xml(
    meta: dict[str, str],
    zip_filename: str,
    download_base_url: str,
    out_xml: str | Path,
) -> Path:
    """Writes a standard QGIS Plugin Repository `plugins.xml` and returns its path."""
    base = download_base_url.strip().rstrip("/")
    if not base:
        raise ValueError("download_base_url must not be empty")
    clean_zip = Path(zip_filename).name
    if not clean_zip:
        raise ValueError("zip_filename must not be empty")

    now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    download_url = f"{base}/{clean_zip}"

    root = ET.Element("plugins")
    plugin_el = ET.SubElement(
        root,
        "pyqgis_plugin",
        {
            "name": meta["name"],
            "version": meta["version"],
        },
    )

    fields: list[tuple[str, str]] = [
        ("description", meta.get("description", "")),
        ("about", meta.get("about", "")),
        ("version", meta["version"]),
        ("qgis_minimum_version", meta["qgisMinimumVersion"]),
        ("qgis_maximum_version", meta.get("qgisMaximumVersion", "4.99")),
        ("homepage", meta.get("homepage", "")),
        ("file_name", clean_zip),
        ("icon", meta.get("icon", "")),
        ("author_name", meta.get("author", "")),
        ("download_url", download_url),
        ("uploaded_by", meta.get("author", "")),
        ("create_date", now_iso),
        ("update_date", now_iso),
        ("experimental", _xml_bool(meta.get("experimental"), default=False)),
        ("deprecated", _xml_bool(meta.get("deprecated"), default=False)),
        ("tracker", meta.get("tracker", "")),
        ("repository", meta.get("repository", "")),
        ("tags", meta.get("tags", "")),
        ("supports_qt6", _xml_bool(meta.get("supportsQt6"), default=True)),
    ]

    for tag, text in fields:
        child = ET.SubElement(plugin_el, tag)
        child.text = text

    tree = ET.ElementTree(root)
    if hasattr(ET, "indent"):
        ET.indent(tree, space="  ")

    xml_path = Path(out_xml)
    xml_path.parent.mkdir(parents=True, exist_ok=True)
    tree.write(xml_path, encoding="utf-8", xml_declaration=True)
    return xml_path


def _build_arg_parser() -> argparse.ArgumentParser:
    repo_root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(
        description="Package the GEHi QGIS plugin into a release ZIP and optional plugins.xml."
    )
    parser.add_argument(
        "--plugin-dir",
        type=Path,
        default=repo_root / "qgis" / "gehi_qgis",
        help="Path to the gehi_qgis plugin directory (default: qgis/gehi_qgis).",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=repo_root / "dist",
        help="Output directory for the packaged ZIP and plugins.xml (default: dist).",
    )
    parser.add_argument(
        "--bundle-binary",
        type=Path,
        default=None,
        help="Optional path to a platform gehi/gehi.exe binary to embed at gehi_qgis/bin/.",
    )
    parser.add_argument(
        "--platform-tag",
        type=str,
        default="",
        help="Optional platform suffix for the archive name (e.g. windows-x86_64, macos-arm64).",
    )
    parser.add_argument(
        "--download-base-url",
        type=str,
        default="",
        help="Optional base URL (e.g. GitHub Releases or Gitee mirror) to generate plugins.xml.",
    )
    parser.add_argument(
        "--xml-out",
        type=Path,
        default=None,
        help="Optional explicit output path for plugins.xml (default: <out-dir>/plugins.xml).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = _build_arg_parser()
    args = parser.parse_args(argv)

    meta = parse_metadata_txt(args.plugin_dir / "metadata.txt")
    zip_path, sha256 = package_plugin_zip(
        args.plugin_dir,
        args.out_dir,
        bundle_binary=args.bundle_binary,
        platform_tag=args.platform_tag,
    )

    print(f"Plugin:  {meta['name']} {meta['version']}")
    print(f"Archive: {zip_path}")
    print(f"SHA-256: {sha256}")

    if args.download_base_url.strip():
        xml_out = args.xml_out if args.xml_out is not None else (args.out_dir / "plugins.xml")
        written_xml = generate_plugins_xml(
            meta=meta,
            zip_filename=zip_path.name,
            download_base_url=args.download_base_url,
            out_xml=xml_out,
        )
        print(f"RepoXML: {written_xml}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
