"""Zero-dependency async binary downloader and native installer dialog for `gehi`.

Downloads platform-matched release archives from GitHub Releases or a user-specified
mirror via Qt's `QNetworkAccessManager`, strictly verifies SHA-256 checksums against
`SHA256SUMS.txt`, safely extracts the binary with path-traversal and symlink rejection,
and persists the installed path via `set_configured_binary_path`.
"""

from __future__ import annotations

import hashlib
import os
import platform
import re
import shutil
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any, BinaryIO

from qgis.PyQt.QtCore import QSettings, QUrl, pyqtSignal
from qgis.PyQt.QtNetwork import QNetworkAccessManager, QNetworkReply, QNetworkRequest
from qgis.PyQt.QtWidgets import (
    QComboBox,
    QDialog,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QProgressBar,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from ..compat import (
    NetworkAttribute,
    NetworkError,
    TextInteractionFlag,
    monospace_font,
)
from ..i18n import tr
from .server_manager import set_configured_binary_path

try:
    from qgis.core import QgsApplication
except Exception:  # pragma: no cover - allows standalone Qt unit testing outside QGIS
    QgsApplication = None  # type: ignore[assignment]

DEFAULT_GITHUB_REPO: str = "P-Coke/GEHi"
MIRROR_SETTINGS_KEY: str = "gehi/download_mirror_url"

ASSET_MAP: dict[tuple[str, str], tuple[str, str]] = {
    ("windows", "x86_64"): ("gehi-x86_64-pc-windows-msvc.zip", "gehi.exe"),
    ("linux", "x86_64"): ("gehi-x86_64-unknown-linux-gnu.tar.gz", "gehi"),
    ("linux", "aarch64"): ("gehi-aarch64-unknown-linux-gnu.tar.gz", "gehi"),
    ("darwin", "aarch64"): ("gehi-aarch64-apple-darwin.tar.gz", "gehi"),
    ("darwin", "x86_64"): ("gehi-x86_64-apple-darwin.tar.gz", "gehi"),
}

_SHA256_HEX_RE = re.compile(r"^[0-9a-fA-F]{64}$")
_CHUNK_SIZE = 65536


def _scoped(owner: Any, scope_name: str, member: str) -> Any:
    scope = getattr(owner, scope_name, None)
    if scope is not None and hasattr(scope, member):
        return getattr(scope, member)
    return getattr(owner, member, None)


def _enable_redirects(request: QNetworkRequest) -> None:
    """Enables safe HTTP redirect following across Qt5 and Qt6."""
    redirect_attr = _scoped(QNetworkRequest, "Attribute", "RedirectPolicyAttribute")
    redirect_policy = _scoped(QNetworkRequest, "RedirectPolicy", "NoLessSafeRedirectPolicy")
    if redirect_attr is not None and redirect_policy is not None:
        request.setAttribute(redirect_attr, redirect_policy)
        return
    follow_attr = _scoped(QNetworkRequest, "Attribute", "FollowRedirectsAttribute")
    if follow_attr is not None:
        request.setAttribute(follow_attr, True)


def _format_size(num_bytes: int) -> str:
    if num_bytes < 0:
        return "--"
    val = float(num_bytes)
    for unit in ("B", "KiB", "MiB", "GiB"):
        if val < 1024.0 or unit == "GiB":
            if unit == "B":
                return f"{int(val)} B"
            return f"{val:.1f} {unit}"
        val /= 1024.0
    return f"{val:.1f} GiB"


def detect_platform_asset(
    system_name: str | None = None,
    machine_name: str | None = None,
) -> tuple[str, str, str | None, str]:
    """Detects the host OS/architecture and maps it to a release asset and binary filename.

    Returns `(os_name, arch, asset_name, binary_name)`. `asset_name` is `None` when the
    current platform is not present in `ASSET_MAP`.
    """
    raw_sys = (system_name if system_name is not None else platform.system()).strip().lower()
    if raw_sys in ("windows", "win32", "cygwin", "msys"):
        os_name = "windows"
    elif raw_sys in ("darwin", "macos", "osx"):
        os_name = "darwin"
    elif raw_sys.startswith("linux"):
        os_name = "linux"
    else:
        os_name = raw_sys or "unknown"

    raw_arch = (machine_name if machine_name is not None else platform.machine()).strip().lower()
    if raw_arch in ("x86_64", "amd64", "x64"):
        arch = "x86_64"
    elif raw_arch in ("aarch64", "arm64"):
        arch = "aarch64"
    else:
        arch = raw_arch or "unknown"

    match = ASSET_MAP.get((os_name, arch))
    if match is not None:
        return os_name, arch, match[0], match[1]
    default_bin = "gehi.exe" if os_name == "windows" else "gehi"
    return os_name, arch, None, default_bin


def parse_sha256sums(text: str) -> dict[str, str]:
    """Parses `SHA256SUMS.txt` content into `{filename: lowercase_64_hex}`."""
    result: dict[str, str] = {}
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            continue
        digest, raw_name = parts[0].strip(), parts[1].strip()
        if not _SHA256_HEX_RE.match(digest):
            continue
        name = raw_name
        if name.startswith("*"):
            name = name[1:]
        while name.startswith("./") or name.startswith(".\\"):
            name = name[2:]
        name = name.strip()
        if not name:
            continue
        result[name] = digest.lower()
    return result


def resolve_release_urls(
    asset_name: str,
    *,
    mirror_base_url: str = "",
    version: str = "latest",
    repo: str = DEFAULT_GITHUB_REPO,
) -> tuple[str, str]:
    """Resolves `(checksums_url, asset_url)` from a custom mirror or GitHub Releases."""
    clean_asset = asset_name.strip().lstrip("/")
    if not clean_asset:
        raise ValueError("asset_name must not be empty")

    mirror = mirror_base_url.strip().rstrip("/")
    if mirror:
        return f"{mirror}/SHA256SUMS.txt", f"{mirror}/{clean_asset}"

    clean_repo = repo.strip().strip("/") or DEFAULT_GITHUB_REPO
    clean_ver = (version or "latest").strip()
    if clean_ver.lower() == "latest":
        base = f"https://github.com/{clean_repo}/releases/latest/download"
    else:
        base = f"https://github.com/{clean_repo}/releases/download/{clean_ver}"
    return f"{base}/SHA256SUMS.txt", f"{base}/{clean_asset}"


def default_managed_bin_dir() -> Path:
    """Returns the plugin-managed binary installation directory."""
    if QgsApplication is not None:
        try:
            qgis_dir = str(QgsApplication.qgisSettingsDirPath() or "").strip()
            if qgis_dir:
                return Path(qgis_dir) / "gehi" / "bin"
        except Exception:
            pass
    if sys.platform == "win32":
        local_app_data = os.environ.get("LOCALAPPDATA", "").strip()
        if local_app_data:
            return Path(local_app_data) / "gehi" / "bin"
        return Path.home() / ".gehi" / "bin"
    return Path.home() / ".local" / "bin"


def _validate_archive_member_path(member_name: str) -> list[str]:
    """Validates an archive entry path against absolute paths and `..` traversal."""
    if not member_name or "\x00" in member_name:
        raise ValueError(f"Invalid archive member name: {member_name!r}")
    if member_name.startswith(("/", "\\")):
        raise ValueError(f"Absolute path rejected in archive: {member_name!r}")
    posix_path = PurePosixPath(member_name)
    win_path = PureWindowsPath(member_name)
    if posix_path.is_absolute() or win_path.is_absolute() or bool(win_path.drive):
        raise ValueError(f"Absolute or drive-qualified path rejected in archive: {member_name!r}")

    normalized = member_name.replace("\\", "/")
    parts = [p for p in normalized.split("/") if p and p != "."]
    if any(p == ".." for p in parts):
        raise ValueError(f"Path traversal rejected in archive: {member_name!r}")
    return parts


def _compute_file_sha256(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(_CHUNK_SIZE)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest().lower()


def _atomic_write_stream(src_stream: BinaryIO, dest_path: Path) -> Path:
    dest_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="wb",
            dir=str(dest_path.parent),
            prefix=".gehi-install-",
            suffix=".tmp",
            delete=False,
        ) as tmp_file:
            tmp_path = Path(tmp_file.name)
            shutil.copyfileobj(src_stream, tmp_file, length=_CHUNK_SIZE)
            tmp_file.flush()
            os.fsync(tmp_file.fileno())
        if os.name != "nt":
            os.chmod(tmp_path, 0o755)
        os.replace(str(tmp_path), str(dest_path))
        tmp_path = None
        return dest_path.resolve()
    finally:
        if tmp_path is not None and tmp_path.exists():
            try:
                tmp_path.unlink()
            except OSError:
                pass


def safe_extract_binary(
    archive_path: Path,
    expected_bin_name: str,
    dest_path: Path,
) -> Path:
    """Safely extracts `expected_bin_name` from a `.zip` or `.tar.gz` archive to `dest_path`.

    Strictly rejects absolute paths, `..` traversal, and tar/zip symlinks or hardlinks,
    then installs atomically via temp file + `os.replace` and `chmod 0755` on Unix.
    """
    if (
        not expected_bin_name
        or "/" in expected_bin_name
        or "\\" in expected_bin_name
        or expected_bin_name in (".", "..")
    ):
        raise ValueError(f"Invalid expected_bin_name: {expected_bin_name!r}")

    archive_path = Path(archive_path)
    dest_path = Path(dest_path)
    lower_name = archive_path.name.lower()

    if lower_name.endswith(".zip"):
        with zipfile.ZipFile(archive_path, "r") as zf:
            matched_info: zipfile.ZipInfo | None = None
            for info in zf.infolist():
                parts = _validate_archive_member_path(info.filename)
                # Reject Unix symlinks encoded in zip external attributes
                unix_mode = (info.external_attr >> 16) & 0o170000
                if unix_mode == 0o120000:
                    raise ValueError(f"Symlink entry rejected in zip archive: {info.filename!r}")
                if info.is_dir():
                    continue
                if parts and parts[-1] == expected_bin_name and matched_info is None:
                    matched_info = info
            if matched_info is None:
                raise ValueError(
                    f"Binary {expected_bin_name!r} not found in archive {archive_path.name!r}"
                )
            with zf.open(matched_info, "r") as src:
                return _atomic_write_stream(src, dest_path)

    if lower_name.endswith((".tar.gz", ".tgz", ".tar")):
        mode = "r:gz" if lower_name.endswith((".tar.gz", ".tgz")) else "r:"
        with tarfile.open(archive_path, mode) as tf:
            matched_member: tarfile.TarInfo | None = None
            for member in tf.getmembers():
                parts = _validate_archive_member_path(member.name)
                if member.issym() or member.islnk():
                    raise ValueError(
                        f"Symlink or hardlink rejected in tar archive: {member.name!r}"
                    )
                if member.ischr() or member.isblk() or member.isfifo():
                    raise ValueError(
                        f"Special device entry rejected in tar archive: {member.name!r}"
                    )
                if member.isfile() and parts and parts[-1] == expected_bin_name:
                    if matched_member is None:
                        matched_member = member
            if matched_member is None:
                raise ValueError(
                    f"Binary {expected_bin_name!r} not found in archive {archive_path.name!r}"
                )
            extracted = tf.extractfile(matched_member)
            if extracted is None:
                raise ValueError(f"Failed to read {expected_bin_name!r} from tar archive")
            with extracted:
                return _atomic_write_stream(extracted, dest_path)

    raise ValueError(f"Unsupported archive format: {archive_path.name!r}")


class BinaryDownloadDialog(QDialog):
    """Native Qt dialog to download, SHA-256 verify, and install the `gehi` CLI binary."""

    binaryInstalled = pyqtSignal(str)

    def __init__(
        self,
        parent: QWidget | None = None,
        *,
        version: str = "latest",
        repo: str = DEFAULT_GITHUB_REPO,
    ) -> None:
        super().__init__(parent)
        self._version = version
        self._repo = repo
        self._os_name, self._arch, self._asset_name, self._binary_name = detect_platform_asset()
        self._install_dir = default_managed_bin_dir()
        self._dest_path = self._install_dir / self._binary_name

        self._nam = QNetworkAccessManager(self)
        self._active_reply: QNetworkReply | None = None
        self._expected_sha256: str | None = None
        self._asset_url: str = ""
        self._tmp_archive_path: Path | None = None
        self._tmp_archive_fh: BinaryIO | None = None
        self._downloading: bool = False

        self.setWindowTitle(tr("Download GEHi Binary"))
        self.setMinimumWidth(480)
        self._build_ui()
        self._load_settings()
        self._sync_ui_state()

    def _build_ui(self) -> None:
        root = QVBoxLayout(self)
        root.setSpacing(10)

        form = QFormLayout()
        form.setSpacing(8)

        if self._asset_name is not None:
            platform_text = f"{self._os_name} / {self._arch} ({self._asset_name})"
        else:
            platform_text = tr(
                "Unsupported platform: {os_name} / {arch}",
                os_name=self._os_name,
                arch=self._arch,
            )
        self._platform_label = QLabel(platform_text, self)
        self._platform_label.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
        self._platform_label.setWordWrap(True)
        form.addRow(tr("Platform & asset"), self._platform_label)

        self._source_combo = QComboBox(self)
        self._source_combo.addItem(tr("GitHub Releases (Official)"), "github")
        self._source_combo.addItem(tr("Custom Mirror URL"), "mirror")
        self._source_combo.currentIndexChanged.connect(self._on_source_changed)
        form.addRow(tr("Download source"), self._source_combo)

        self._mirror_edit = QLineEdit(self)
        self._mirror_edit.setPlaceholderText("https://mirror.example.com/gehi/releases/latest")
        form.addRow(tr("Mirror base URL"), self._mirror_edit)

        self._target_label = QLabel(str(self._dest_path), self)
        self._target_label.setFont(monospace_font(self.font()))
        self._target_label.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
        self._target_label.setWordWrap(True)
        form.addRow(tr("Install target"), self._target_label)

        root.addLayout(form)

        self._progress_bar = QProgressBar(self)
        self._progress_bar.setRange(0, 100)
        self._progress_bar.setValue(0)
        root.addWidget(self._progress_bar)

        self._status_label = QLabel(tr("Ready to download."), self)
        self._status_label.setWordWrap(True)
        root.addWidget(self._status_label)

        btn_row = QHBoxLayout()
        btn_row.addStretch(1)

        self._download_btn = QPushButton(tr("Download & Install"), self)
        self._download_btn.clicked.connect(self._start_download)
        btn_row.addWidget(self._download_btn)

        self._cancel_btn = QPushButton(tr("Cancel"), self)
        self._cancel_btn.clicked.connect(self._cancel_download)
        btn_row.addWidget(self._cancel_btn)

        self._close_btn = QPushButton(tr("Close"), self)
        self._close_btn.clicked.connect(self.reject)
        btn_row.addWidget(self._close_btn)

        root.addLayout(btn_row)

    def _load_settings(self) -> None:
        saved_mirror = str(QSettings().value(MIRROR_SETTINGS_KEY, "") or "").strip()
        self._mirror_edit.setText(saved_mirror)
        if saved_mirror:
            self._source_combo.setCurrentIndex(1)
        else:
            self._source_combo.setCurrentIndex(0)

    def _on_source_changed(self, _index: int) -> None:
        self._sync_ui_state()

    def _sync_ui_state(self) -> None:
        use_mirror = self._source_combo.currentData() == "mirror"
        self._mirror_edit.setEnabled(use_mirror and not self._downloading)
        self._source_combo.setEnabled(not self._downloading)
        self._download_btn.setEnabled((self._asset_name is not None) and not self._downloading)
        self._cancel_btn.setEnabled(self._downloading)

    def _make_request(self, url: str) -> QNetworkRequest:
        req = QNetworkRequest(QUrl(url))
        _enable_redirects(req)
        req.setRawHeader(b"User-Agent", b"GEHi-QGIS-Plugin")
        if hasattr(req, "setTransferTimeout"):
            req.setTransferTimeout(60_000)
        return req

    def _start_download(self) -> None:
        if self._downloading or self._asset_name is None:
            return

        use_mirror = self._source_combo.currentData() == "mirror"
        mirror_url = self._mirror_edit.text().strip() if use_mirror else ""
        if use_mirror:
            if not mirror_url.startswith(("http://", "https://")):
                self._status_label.setText(
                    tr("Please enter a valid http:// or https:// mirror base URL.")
                )
                return
            QSettings().setValue(MIRROR_SETTINGS_KEY, mirror_url)
        else:
            QSettings().setValue(MIRROR_SETTINGS_KEY, "")

        try:
            checksums_url, asset_url = resolve_release_urls(
                self._asset_name,
                mirror_base_url=mirror_url,
                version=self._version,
                repo=self._repo,
            )
        except ValueError as exc:
            self._status_label.setText(str(exc))
            return

        self._asset_url = asset_url
        self._expected_sha256 = None
        self._downloading = True
        self._sync_ui_state()
        self._progress_bar.setRange(0, 0)
        self._status_label.setText(tr("Fetching SHA256SUMS.txt..."))

        req = self._make_request(checksums_url)
        reply = self._nam.get(req)
        self._active_reply = reply
        reply.finished.connect(lambda r=reply: self._on_checksums_finished(r))

    def _on_checksums_finished(self, reply: QNetworkReply) -> None:
        if self._active_reply is reply:
            self._active_reply = None
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if not self._downloading or err == NetworkError.OperationCanceledError:
            self._finish_with_status(tr("Download cancelled."), reset_bar=True)
            return

        if err != NetworkError.NoError or (http_status and http_status >= 400):
            detail = f"HTTP {http_status}" if http_status >= 400 else err_str
            self._finish_with_status(
                tr("Failed to fetch checksums: {error}", error=detail),
                reset_bar=True,
            )
            return

        sums = parse_sha256sums(raw.decode("utf-8", errors="replace"))
        assert self._asset_name is not None
        expected = sums.get(self._asset_name)
        if not expected:
            self._finish_with_status(
                tr("Checksum entry not found for {asset}.", asset=self._asset_name),
                reset_bar=True,
            )
            return

        self._expected_sha256 = expected
        self._begin_archive_download()

    def _begin_archive_download(self) -> None:
        assert self._asset_name is not None
        suffix = ".zip" if self._asset_name.lower().endswith(".zip") else ".tar.gz"
        try:
            self._install_dir.mkdir(parents=True, exist_ok=True)
            tmp = tempfile.NamedTemporaryFile(
                mode="wb",
                dir=str(self._install_dir),
                prefix=".gehi-dl-",
                suffix=suffix,
                delete=False,
            )
            self._tmp_archive_path = Path(tmp.name)
            self._tmp_archive_fh = tmp
        except OSError as exc:
            self._finish_with_status(
                tr("Failed to prepare temporary download file: {error}", error=str(exc)),
                reset_bar=True,
            )
            return

        self._progress_bar.setRange(0, 100)
        self._progress_bar.setValue(0)
        self._status_label.setText(tr("Downloading {asset}...", asset=self._asset_name))

        req = self._make_request(self._asset_url)
        reply = self._nam.get(req)
        self._active_reply = reply
        reply.readyRead.connect(lambda r=reply: self._on_archive_ready_read(r))
        reply.downloadProgress.connect(self._on_download_progress)
        reply.finished.connect(lambda r=reply: self._on_archive_finished(r))

    def _on_archive_ready_read(self, reply: QNetworkReply) -> None:
        if self._tmp_archive_fh is None:
            return
        chunk = bytes(reply.readAll())
        if chunk:
            try:
                self._tmp_archive_fh.write(chunk)
            except OSError:
                reply.abort()

    def _on_download_progress(self, received: int, total: int) -> None:
        if not self._downloading:
            return
        if total > 0:
            self._progress_bar.setRange(0, 100)
            pct = max(0, min(100, int((received * 100) / total)))
            self._progress_bar.setValue(pct)
            self._status_label.setText(
                tr(
                    "Downloading {asset}: {received} / {total} ({pct}%)",
                    asset=self._asset_name or "",
                    received=_format_size(received),
                    total=_format_size(total),
                    pct=pct,
                )
            )
        else:
            self._progress_bar.setRange(0, 0)
            self._status_label.setText(
                tr(
                    "Downloading {asset}: {received}",
                    asset=self._asset_name or "",
                    received=_format_size(received),
                )
            )

    def _close_temp_archive(self, *, remove: bool) -> Path | None:
        fh = self._tmp_archive_fh
        self._tmp_archive_fh = None
        if fh is not None:
            try:
                fh.flush()
                fh.close()
            except OSError:
                pass
        path = self._tmp_archive_path
        if remove:
            self._tmp_archive_path = None
            if path is not None and path.exists():
                try:
                    path.unlink()
                except OSError:
                    pass
            return None
        return path

    def _on_archive_finished(self, reply: QNetworkReply) -> None:
        if self._active_reply is reply:
            self._active_reply = None
        # Drain any trailing unread bytes before closing
        if self._tmp_archive_fh is not None:
            tail = bytes(reply.readAll())
            if tail:
                try:
                    self._tmp_archive_fh.write(tail)
                except OSError:
                    pass

        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        err_str = reply.errorString()
        reply.deleteLater()

        if not self._downloading or err == NetworkError.OperationCanceledError:
            self._close_temp_archive(remove=True)
            self._finish_with_status(tr("Download cancelled."), reset_bar=True)
            return

        if err != NetworkError.NoError or (http_status and http_status >= 400):
            self._close_temp_archive(remove=True)
            detail = f"HTTP {http_status}" if http_status >= 400 else err_str
            self._finish_with_status(
                tr("Archive download failed: {error}", error=detail),
                reset_bar=True,
            )
            return

        archive_path = self._close_temp_archive(remove=False)
        if archive_path is None or not archive_path.is_file():
            self._finish_with_status(tr("Downloaded archive is missing."), reset_bar=True)
            return

        try:
            self._status_label.setText(tr("Verifying SHA-256 checksum..."))
            actual_sha = _compute_file_sha256(archive_path)
            if self._expected_sha256 is None or actual_sha != self._expected_sha256.lower():
                self._finish_with_status(
                    tr("SHA-256 checksum verification failed; installation aborted."),
                    reset_bar=True,
                )
                return

            self._status_label.setText(tr("Extracting binary..."))
            installed = safe_extract_binary(archive_path, self._binary_name, self._dest_path)
            set_configured_binary_path(str(installed))
            self._progress_bar.setRange(0, 100)
            self._progress_bar.setValue(100)
            self._downloading = False
            self._sync_ui_state()
            self._status_label.setText(
                tr("Installed successfully to {path}", path=str(installed))
            )
            self.binaryInstalled.emit(str(installed))
        except Exception as exc:
            self._finish_with_status(
                tr("Installation failed: {error}", error=str(exc)),
                reset_bar=True,
            )
        finally:
            self._close_temp_archive(remove=True)

    def _finish_with_status(self, message: str, *, reset_bar: bool = False) -> None:
        self._downloading = False
        if reset_bar:
            self._progress_bar.setRange(0, 100)
            self._progress_bar.setValue(0)
        self._status_label.setText(message)
        self._sync_ui_state()

    def _cancel_download(self) -> None:
        if not self._downloading:
            return
        self._downloading = False
        reply = self._active_reply
        self._active_reply = None
        if reply is not None:
            try:
                reply.abort()
            except Exception:
                pass
        self._close_temp_archive(remove=True)
        self._finish_with_status(tr("Download cancelled."), reset_bar=True)

    def reject(self) -> None:
        self._cancel_download()
        super().reject()

    def closeEvent(self, event: Any) -> None:  # noqa: N802
        self._cancel_download()
        super().closeEvent(event)
