#!/usr/bin/env python3
"""Zero-dependency runtime detector & bootstrapper for the GEHi Agent Skill.

Default mode (no --install) inspects `gehi` CLI, Python `gehi` wheel, and GDAL
tools and prints a single-line JSON report on stdout.

Install modes:
  --install cli     Download platform single-file CLI from GitHub Releases,
                    verify SHA256SUMS.txt, and install into a user bin dir
                    without touching any Python environment.
  --install python  Install `gehi` wheel from PyPI into the active venv/conda
                    environment (on demand for NumPy/GeoPandas/Python scripts).
  --install all     Install both CLI and Python SDK.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.metadata
import json
import os
import platform
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request
import zipfile
from pathlib import Path
from typing import Any

DEFAULT_REPO = "P-Coke/GEHi"

ASSET_MAP: dict[tuple[str, str], tuple[str, str]] = {
    ("windows", "x86_64"): ("gehi-x86_64-pc-windows-msvc.zip", "gehi.exe"),
    ("linux", "x86_64"): ("gehi-x86_64-unknown-linux-gnu.tar.gz", "gehi"),
    ("linux", "aarch64"): ("gehi-aarch64-unknown-linux-gnu.tar.gz", "gehi"),
    ("darwin", "aarch64"): ("gehi-aarch64-apple-darwin.tar.gz", "gehi"),
    ("darwin", "x86_64"): ("gehi-x86_64-apple-darwin.tar.gz", "gehi"),
}


def detect_platform() -> dict[str, str | None]:
    sys_raw = platform.system().lower()
    if sys_raw.startswith("win"):
        os_name = "windows"
    elif sys_raw == "darwin":
        os_name = "darwin"
    elif sys_raw == "linux":
        os_name = "linux"
    else:
        os_name = sys_raw

    mach_raw = platform.machine().lower()
    if mach_raw in {"x86_64", "amd64", "x64"}:
        arch = "x86_64"
    elif mach_raw in {"aarch64", "arm64"}:
        arch = "aarch64"
    else:
        arch = mach_raw

    asset_info = ASSET_MAP.get((os_name, arch))
    return {
        "os": os_name,
        "arch": arch,
        "release_asset": asset_info[0] if asset_info else None,
        "binary_name": asset_info[1] if asset_info else ("gehi.exe" if os_name == "windows" else "gehi"),
    }


def _candidate_user_bin_dirs(os_name: str) -> list[Path]:
    home = Path.home()
    dirs: list[Path] = []
    if os_name == "windows":
        local_app = os.environ.get("LOCALAPPDATA")
        if local_app:
            dirs.append(Path(local_app) / "gehi" / "bin")
        dirs.extend([home / ".local" / "bin", home / ".cargo" / "bin"])
    else:
        dirs.extend([home / ".local" / "bin", home / ".cargo" / "bin", home / "bin"])
    return dirs


def _probe_cli_version(cli_path: str) -> str | None:
    try:
        proc = subprocess.run(
            [cli_path, "--version"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
    except OSError:
        return None
    if proc.returncode != 0:
        return None
    out = (proc.stdout or proc.stderr).strip()
    return out.splitlines()[0] if out else None


def find_cli(os_name: str, binary_name: str, extra_dirs: list[Path] | None = None) -> dict[str, Any]:
    env_bin = os.environ.get("GEHI_BIN", "").strip()
    if env_bin:
        env_path = Path(env_bin).expanduser()
        if env_path.is_file():
            resolved = env_path.resolve()
            return {
                "installed": True,
                "path": str(resolved),
                "in_path": resolved.parent in _path_entries(),
                "version": _probe_cli_version(str(resolved)),
            }

    which_hit = shutil.which("gehi") or shutil.which(binary_name)
    if which_hit:
        return {
            "installed": True,
            "path": str(Path(which_hit).resolve()),
            "in_path": True,
            "version": _probe_cli_version(which_hit),
        }

    search_dirs: list[Path] = []
    if extra_dirs:
        search_dirs.extend(extra_dirs)
    cwd = Path.cwd()
    if (cwd / "Cargo.toml").is_file():
        search_dirs.extend([cwd / "target" / "release-cli", cwd / "target" / "release"])
    search_dirs.extend(_candidate_user_bin_dirs(os_name))

    seen: set[Path] = set()
    for d in search_dirs:
        if d in seen:
            continue
        seen.add(d)
        candidate = d / binary_name
        if candidate.is_file():
            return {
                "installed": True,
                "path": str(candidate.resolve()),
                "in_path": False,
                "version": _probe_cli_version(str(candidate)),
            }

    return {"installed": False, "path": None, "in_path": False, "version": None}


def detect_python_sdk() -> dict[str, Any]:
    try:
        ver = importlib.metadata.version("gehi")
    except importlib.metadata.PackageNotFoundError:
        return {"installed": False, "version": None, "python": sys.executable}
    return {"installed": True, "version": ver, "python": sys.executable}


def detect_gdal() -> dict[str, str | None]:
    return {
        "gdalwarp": shutil.which("gdalwarp"),
        "gdal_translate": shutil.which("gdal_translate"),
    }


def _path_entries() -> set[Path]:
    raw = os.environ.get("PATH", "")
    out: set[Path] = set()
    for item in raw.split(os.pathsep):
        if item.strip():
            try:
                out.add(Path(item).expanduser().resolve())
            except OSError:
                continue
    return out


def _is_writable_dir(path: Path) -> bool:
    try:
        path.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=path, prefix=".gehi-probe-", delete=True):
            pass
        return True
    except OSError:
        return False


def choose_install_dir(os_name: str, explicit_dir: str | None) -> Path:
    if explicit_dir:
        target = Path(explicit_dir).expanduser()
        target.mkdir(parents=True, exist_ok=True)
        return target

    path_set = _path_entries()
    candidates = _candidate_user_bin_dirs(os_name)
    for c in candidates:
        try:
            resolved = c.expanduser().resolve()
        except OSError:
            continue
        if resolved in path_set and _is_writable_dir(resolved):
            return resolved

    default_dir = candidates[0]
    default_dir.mkdir(parents=True, exist_ok=True)
    return default_dir


def _build_opener(proxy: str | None) -> urllib.request.OpenerDirector:
    handlers: list[urllib.request.BaseHandler] = []
    if proxy:
        handlers.append(urllib.request.ProxyHandler({"http": proxy, "https": proxy}))
    return urllib.request.build_opener(*handlers)


def _http_get_bytes(opener: urllib.request.OpenerDirector, url: str, timeout: float) -> bytes:
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "gehi-skill-bootstrap/1.1",
            "Accept": "application/octet-stream, application/vnd.github+json, text/plain, */*",
        },
    )
    with opener.open(req, timeout=timeout) as resp:
        return bytes(resp.read())


def parse_sha256sums(text: str) -> dict[str, str]:
    sums: dict[str, str] = {}
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            continue
        digest, name = parts[0].lower(), parts[1].strip()
        if name.startswith("*"):
            name = name[1:]
        if name.startswith("./"):
            name = name[2:]
        if len(digest) == 64 and all(c in "0123456789abcdef" for c in digest):
            sums[Path(name).name] = digest
    return sums


def _validate_archive_member_name(name: str) -> None:
    normalized = name.replace("\\", "/")
    if normalized.startswith("/") or (len(normalized) >= 2 and normalized[1] == ":"):
        raise ValueError(f"Unsafe absolute archive member path: {name!r}")
    parts = [p for p in normalized.split("/") if p]
    if any(p == ".." for p in parts):
        raise ValueError(f"Unsafe parent traversal in archive member path: {name!r}")


def extract_single_binary(archive_path: Path, expected_bin_name: str, dest_path: Path) -> Path:
    dest_path.parent.mkdir(parents=True, exist_ok=True)
    payload: bytes | None = None

    if archive_path.name.endswith(".zip"):
        with zipfile.ZipFile(archive_path, "r") as zf:
            for info in zf.infolist():
                _validate_archive_member_name(info.filename)
                if info.is_dir():
                    continue
                if Path(info.filename.replace("\\", "/")).name == expected_bin_name:
                    payload = zf.read(info)
                    break
    elif archive_path.name.endswith(".tar.gz") or archive_path.name.endswith(".tgz"):
        with tarfile.open(archive_path, "r:gz") as tf:
            for member in tf.getmembers():
                _validate_archive_member_name(member.name)
                if member.issym() or member.islnk():
                    raise ValueError(f"Unsafe symlink/hardlink in archive: {member.name!r}")
                if not member.isfile():
                    continue
                if Path(member.name.replace("\\", "/")).name == expected_bin_name:
                    extracted = tf.extractfile(member)
                    if extracted is not None:
                        payload = extracted.read()
                        break
    else:
        raise ValueError(f"Unsupported archive format: {archive_path.name}")

    if payload is None:
        raise RuntimeError(f"Binary '{expected_bin_name}' not found inside archive '{archive_path.name}'")

    fd, tmp_name = tempfile.mkstemp(dir=dest_path.parent, prefix=".gehi-bin-", suffix=".tmp")
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(payload)
            f.flush()
            os.fsync(f.fileno())
        if os.name != "nt":
            os.chmod(tmp_path, stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)
        os.replace(tmp_path, dest_path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise

    return dest_path


def _try_add_windows_user_path(bin_dir: Path) -> bool:
    if os.name != "nt":
        return False
    try:
        import winreg

        target = str(bin_dir.resolve())
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment", 0, winreg.KEY_READ | winreg.KEY_WRITE) as key:
            try:
                current, reg_type = winreg.QueryValueEx(key, "Path")
            except FileNotFoundError:
                current, reg_type = "", winreg.REG_EXPAND_SZ
            entries = [e.strip() for e in str(current).split(";") if e.strip()]
            if any(e.lower() == target.lower() for e in entries):
                return True
            new_val = ";".join([*entries, target]) if entries else target
            winreg.SetValueEx(key, "Path", 0, reg_type, new_val)
            return True
    except OSError:
        return False


def _resolve_release_base_url(
    opener: urllib.request.OpenerDirector,
    repo: str,
    version: str,
    explicit_base_url: str | None,
    timeout: float,
) -> tuple[str, str]:
    if explicit_base_url:
        return explicit_base_url.rstrip("/"), version
    if version != "latest":
        tag = version if version.startswith("v") else f"v{version}"
        return f"https://github.com/{repo}/releases/download/{tag}", tag

    api_url = f"https://api.github.com/repos/{repo}/releases/latest"
    try:
        raw = _http_get_bytes(opener, api_url, timeout=min(timeout, 20.0))
        tag = json.loads(raw.decode("utf-8"))["tag_name"]
        return f"https://github.com/{repo}/releases/download/{tag}", str(tag)
    except Exception:
        return f"https://github.com/{repo}/releases/latest/download", "latest"


def install_cli(
    *,
    version: str = "latest",
    repo: str = DEFAULT_REPO,
    release_base_url: str | None = None,
    bin_dir: str | None = None,
    proxy: str | None = None,
    timeout: float = 60.0,
    update_path: bool = True,
) -> dict[str, Any]:
    plat = detect_platform()
    os_name = plat["os"] or ""
    asset_name = plat["release_asset"]
    bin_name = plat["binary_name"] or "gehi"
    if not asset_name:
        raise RuntimeError(
            f"No prebuilt GEHi CLI binary for platform {plat['os']}/{plat['arch']}; "
            "build from source with `cargo build --release -p gehi-cli` or use `pip install gehi`."
        )

    opener = _build_opener(proxy)
    base_url, resolved_tag = _resolve_release_base_url(opener, repo, version, release_base_url, timeout)

    sums_url = f"{base_url}/SHA256SUMS.txt"
    asset_url = f"{base_url}/{asset_name}"
    sums_bytes = _http_get_bytes(opener, sums_url, timeout=timeout)
    checksums = parse_sha256sums(sums_bytes.decode("utf-8"))
    expected_sha = checksums.get(asset_name)
    if not expected_sha:
        raise RuntimeError(f"Checksum for '{asset_name}' not found in {sums_url}")

    archive_bytes = _http_get_bytes(opener, asset_url, timeout=timeout)
    actual_sha = hashlib.sha256(archive_bytes).hexdigest().lower()
    if actual_sha != expected_sha:
        raise RuntimeError(
            f"SHA-256 mismatch for '{asset_name}': expected {expected_sha}, got {actual_sha}"
        )

    install_dir = choose_install_dir(os_name, bin_dir)
    dest_path = install_dir / bin_name

    with tempfile.TemporaryDirectory(prefix="gehi-dl-") as tmp_dir:
        archive_path = Path(tmp_dir) / asset_name
        archive_path.write_bytes(archive_bytes)
        extract_single_binary(archive_path, bin_name, dest_path)

    in_path = install_dir.resolve() in _path_entries()
    path_updated = False
    if update_path and not in_path and os_name == "windows" and bin_dir is None:
        path_updated = _try_add_windows_user_path(install_dir)

    installed_ver = _probe_cli_version(str(dest_path))
    return {
        "action": "install_cli",
        "tag": resolved_tag,
        "asset": asset_name,
        "sha256": actual_sha,
        "sha256_verified": True,
        "cli_path": str(dest_path.resolve()),
        "in_path": in_path,
        "user_path_updated": path_updated,
        "version": installed_ver,
    }


def _in_isolated_python_env() -> bool:
    return bool(
        sys.prefix != getattr(sys, "base_prefix", sys.prefix)
        or os.environ.get("VIRTUAL_ENV")
        or os.environ.get("CONDA_PREFIX")
    )


def install_python_sdk(
    *,
    version: str | None = None,
    index_url: str | None = None,
    allow_system: bool = False,
) -> dict[str, Any]:
    if not allow_system and not _in_isolated_python_env():
        raise RuntimeError(
            "Refusing to install Python `gehi` into system Python to avoid PEP 668 / global pollution. "
            "Activate a project venv/conda environment or pass --allow-system explicitly."
        )

    pkg = f"gehi=={version.lstrip('v')}" if version and version != "latest" else "gehi"
    cmd = [sys.executable, "-m", "pip", "install", "--upgrade", pkg]
    if index_url:
        cmd.extend(["--index-url", index_url])

    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"pip install failed (exit {proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}")

    return {
        "action": "install_python",
        "package": pkg,
        "python": sys.executable,
        "version": detect_python_sdk()["version"],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Inspect or bootstrap GEHi CLI (default) and optional Python SDK.",
    )
    parser.add_argument(
        "--install",
        choices=["cli", "python", "all"],
        default=None,
        help="Install target runtime: cli (single-file binary), python (PyPI wheel), or all.",
    )
    parser.add_argument("--version", default="latest", help="Release tag/version (default: latest).")
    parser.add_argument("--repo", default=DEFAULT_REPO, help=f"GitHub repository (default: {DEFAULT_REPO}).")
    parser.add_argument("--release-base-url", default=None, help="Override release download base URL (mirror/testing).")
    parser.add_argument("--bin-dir", default=None, help="Override target directory for the CLI binary.")
    parser.add_argument("--proxy", default=None, help="Optional HTTP/HTTPS proxy URL for downloading CLI release.")
    parser.add_argument("--index-url", default=None, help="Optional PyPI index URL for --install python.")
    parser.add_argument("--allow-system", action="store_true", help="Allow installing Python SDK outside venv/conda.")
    parser.add_argument("--no-path-update", action="store_true", help="Skip updating user PATH on Windows.")
    parser.add_argument("--timeout", type=float, default=60.0, help="HTTP timeout in seconds (default: 60).")
    args = parser.parse_args(argv)

    plat = detect_platform()
    extra_dirs = [Path(args.bin_dir).expanduser()] if args.bin_dir else None
    actions: list[dict[str, Any]] = []

    try:
        if args.install in {"cli", "all"}:
            actions.append(
                install_cli(
                    version=args.version,
                    repo=args.repo,
                    release_base_url=args.release_base_url,
                    bin_dir=args.bin_dir,
                    proxy=args.proxy,
                    timeout=args.timeout,
                    update_path=not args.no_path_update,
                )
            )
        if args.install in {"python", "all"}:
            actions.append(
                install_python_sdk(
                    version=args.version,
                    index_url=args.index_url,
                    allow_system=args.allow_system,
                )
            )
    except Exception as exc:
        err_payload = {
            "ok": False,
            "error": str(exc),
            "hint": (
                "If GitHub Releases is unreachable, pass --proxy <URL>, download manually from "
                f"https://github.com/{args.repo}/releases, or use `pip install gehi` inside a venv as fallback."
            ),
            "platform": plat,
        }
        print(json.dumps(err_payload, ensure_ascii=False))
        return 1

    status = {
        "ok": True,
        "cli": find_cli(plat["os"] or "", plat["binary_name"] or "gehi", extra_dirs=extra_dirs),
        "python_sdk": detect_python_sdk(),
        "gdal": detect_gdal(),
        "platform": plat,
        "actions": actions,
    }
    print(json.dumps(status, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
