"""Lazy QProcess supervisor for `gehi serve --port 0 --watch-stdin`.

Guarantees:
- Never spawned during QGIS startup; only starts on first user action or .qgz GEHi layer load.
- Parses the single-line JSON readiness handshake from stdout to obtain port + auth token.
- Auto-restarts with bounded backoff on unexpected crash and notifies LayerController to reconnect.
- Closes stdin cleanly on shutdown so `gehi serve --watch-stdin` exits with zero zombie processes.
"""

from __future__ import annotations

import json
import os
import shutil
import stat
import sys
from pathlib import Path
from typing import Any

from qgis.PyQt.QtCore import QObject, QProcess, QSettings, QTimer, pyqtSignal

from ..compat import ProcessChannelMode, ProcessState
from ..i18n import tr
from .state import ServerInfo

_SETTINGS_BIN_KEY = "gehi/binary_path"
_HANDSHAKE_TIMEOUT_MS = 12_000
_MAX_RESTART_ATTEMPTS = 3


def binary_filename() -> str:
    return "gehi.exe" if sys.platform == "win32" else "gehi"


def parse_handshake_line(line: str) -> ServerInfo | None:
    """Parses and validates a single-line JSON readiness handshake emitted by `gehi serve`."""
    cleaned = line.strip()
    if not cleaned or not cleaned.startswith("{"):
        return None
    try:
        data = json.loads(cleaned)
    except Exception:
        return None
    if not isinstance(data, dict) or data.get("status") != "ready":
        return None
    url = data.get("url")
    host = data.get("host")
    port = data.get("port")
    if not isinstance(url, str) or not url.startswith("http"):
        return None
    if not isinstance(port, int) or port <= 0 or port > 65535:
        return None
    token_raw = data.get("token")
    token = str(token_raw) if isinstance(token_raw, str) and token_raw else None
    return ServerInfo(
        url=url.rstrip("/"),
        host=str(host or "127.0.0.1"),
        port=port,
        token=token,
        api_version=int(data.get("api_version", 1)),
        gehi_version=str(data.get("gehi_version", "")),
        pid=int(data.get("pid", 0)),
    )


def discover_gehi_binary(
    custom_path: str | None = None,
    plugin_dir: Path | None = None,
    repo_root: Path | None = None,
) -> str | None:
    """Resolves the `gehi` CLI binary using deterministic priority order:

    1. User-configured path (QSettings `gehi/binary_path` or explicit `custom_path`)
    2. Plugin-managed directory (`<plugin_dir>/bin/gehi[.exe]` or `~/.gehi/bin/gehi[.exe]`)
    3. System `PATH`
    4. Development repository `target/release-cli/gehi[.exe]` (fallback `target/release/gehi[.exe]`)
    """
    exe = binary_filename()

    # 1. Explicit custom path
    if custom_path:
        p = Path(custom_path).expanduser()
        if p.is_file():
            return str(p.resolve())

    # 2. Plugin-managed directory + user home managed directory
    candidates: list[Path] = []
    pdir = plugin_dir if plugin_dir is not None else Path(__file__).resolve().parents[1]
    candidates.append(pdir / "bin" / exe)
    candidates.append(Path.home() / ".gehi" / "bin" / exe)
    for cand in candidates:
        if cand.is_file():
            return str(cand.resolve())

    # 3. System PATH
    found_path = shutil.which(exe) or shutil.which("gehi")
    if found_path and Path(found_path).is_file():
        return str(Path(found_path).resolve())

    # 4. Development repository build outputs (search upward from plugin_dir for Cargo.toml)
    search_roots: list[Path] = []
    if repo_root is not None:
        search_roots.append(Path(repo_root))
    else:
        cur = pdir
        for _ in range(5):
            if (cur / "Cargo.toml").is_file():
                search_roots.append(cur)
                break
            if cur.parent == cur:
                break
            cur = cur.parent

    for root in search_roots:
        for rel in (
            Path("target") / "release-cli" / exe,
            Path("target") / "release" / exe,
            Path("target") / "debug" / exe,
        ):
            cand = root / rel
            if cand.is_file():
                return str(cand.resolve())

    return None


def get_configured_binary_path() -> str:
    return str(QSettings().value(_SETTINGS_BIN_KEY, "") or "").strip()


def set_configured_binary_path(path: str) -> None:
    QSettings().setValue(_SETTINGS_BIN_KEY, path.strip())


class ServerManager(QObject):
    """Supervises a single local `gehi serve` child process via Qt QProcess."""

    serverReady = pyqtSignal(object)  # ServerInfo
    serverRestarted = pyqtSignal(object)  # ServerInfo
    serverStopped = pyqtSignal()
    serverError = pyqtSignal(str)
    binaryMissing = pyqtSignal()

    def __init__(self, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self._proc: QProcess | None = None
        self._server_info: ServerInfo | None = None
        self._stdout_buf: bytes = b""
        self._stderr_tail: list[str] = []
        self._want_running: bool = False
        self._restarting: bool = False
        self._restart_attempts: int = 0
        self._stopping: bool = False

        self._handshake_timer = QTimer(self)
        self._handshake_timer.setSingleShot(True)
        self._handshake_timer.timeout.connect(self._on_handshake_timeout)

        self._restart_timer = QTimer(self)
        self._restart_timer.setSingleShot(True)
        self._restart_timer.timeout.connect(self._spawn_process)

    @property
    def server_info(self) -> ServerInfo | None:
        return self._server_info

    @property
    def is_running(self) -> bool:
        return (
            self._server_info is not None
            and self._proc is not None
            and self._proc.state() == ProcessState.Running
        )

    @property
    def is_starting(self) -> bool:
        return (
            self._server_info is None
            and self._proc is not None
            and self._proc.state() != ProcessState.NotRunning
        )

    def ensure_started(self) -> bool:
        """Ensures `gehi serve` is running or starting. Returns False only if binary is missing."""
        self._want_running = True
        if self.is_running:
            return True
        if self.is_starting:
            return True
        self._restart_attempts = 0
        return self._spawn_process()

    def restart(self) -> bool:
        """Cleanly restarts `gehi serve` (e.g. after binary path update)."""
        self.stop()
        self._want_running = True
        self._restarting = True
        self._restart_attempts = 0
        return self._spawn_process()

    def stop(self) -> None:
        """Gracefully stops `gehi serve` via stdin EOF (`--watch-stdin`), avoiding zombie processes."""
        self._want_running = False
        self._restarting = False
        self._stopping = True
        self._handshake_timer.stop()
        self._restart_timer.stop()

        proc = self._proc
        self._proc = None
        self._server_info = None
        self._stdout_buf = b""

        if proc is not None:
            try:
                proc.readyReadStandardOutput.disconnect()
                proc.readyReadStandardError.disconnect()
                proc.finished.disconnect()
                proc.errorOccurred.disconnect()
            except Exception:
                pass
            if proc.state() != ProcessState.NotRunning:
                # Closing stdin triggers immediate clean shutdown via --watch-stdin
                proc.closeWriteChannel()
                if not proc.waitForFinished(1800):
                    proc.terminate()
                    if not proc.waitForFinished(800):
                        proc.kill()
                        proc.waitForFinished(500)
            proc.deleteLater()

        self._stopping = False
        self.serverStopped.emit()

    def _spawn_process(self) -> bool:
        custom = get_configured_binary_path() or None
        binary = discover_gehi_binary(custom_path=custom)
        if not binary:
            self._want_running = False
            self.binaryMissing.emit()
            return False

        ensure_executable(binary)

        self._stdout_buf = b""
        self._stderr_tail.clear()
        self._server_info = None

        proc = QProcess(self)
        proc.setProcessChannelMode(ProcessChannelMode.SeparateChannels)
        proc.readyReadStandardOutput.connect(self._on_stdout_ready)
        proc.readyReadStandardError.connect(self._on_stderr_ready)
        proc.finished.connect(self._on_process_finished)
        proc.errorOccurred.connect(self._on_process_error)

        args = [
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--watch-stdin",
        ]
        self._proc = proc
        self._handshake_timer.start(_HANDSHAKE_TIMEOUT_MS)
        proc.start(binary, args)
        return True

    def _on_stdout_ready(self) -> None:
        if self._proc is None:
            return
        chunk = bytes(self._proc.readAllStandardOutput())
        if not chunk:
            return
        self._stdout_buf += chunk
        while b"\n" in self._stdout_buf:
            raw_line, self._stdout_buf = self._stdout_buf.split(b"\n", 1)
            line = raw_line.decode("utf-8", errors="replace").strip()
            if self._server_info is None:
                info = parse_handshake_line(line)
                if info is not None:
                    self._handshake_timer.stop()
                    self._server_info = info
                    was_restart = self._restarting
                    self._restarting = False
                    self._restart_attempts = 0
                    if was_restart:
                        self.serverRestarted.emit(info)
                    else:
                        self.serverReady.emit(info)

    def _on_stderr_ready(self) -> None:
        if self._proc is None:
            return
        chunk = bytes(self._proc.readAllStandardError()).decode("utf-8", errors="replace")
        for ln in chunk.splitlines():
            stripped = ln.strip()
            if stripped:
                self._stderr_tail.append(stripped)
                if len(self._stderr_tail) > 12:
                    self._stderr_tail.pop(0)

    def _on_handshake_timeout(self) -> None:
        if self._server_info is not None:
            return
        detail = self._stderr_tail[-1] if self._stderr_tail else "handshake timeout"
        self.stop()
        self.serverError.emit(tr("GEHi service error: {error}", error=detail))

    def _on_process_error(self, _err: Any) -> None:
        if self._stopping:
            return
        if self._proc is not None and self._server_info is None:
            self._handshake_timer.stop()
            detail = self._proc.errorString() or "process start failed"
            self.serverError.emit(tr("GEHi service error: {error}", error=detail))

    def _on_process_finished(self, exit_code: int, _exit_status: Any) -> None:
        self._handshake_timer.stop()
        if self._stopping:
            return

        had_ready = self._server_info is not None
        self._server_info = None
        if self._proc is not None:
            self._proc.deleteLater()
            self._proc = None

        if not self._want_running:
            self.serverStopped.emit()
            return

        if had_ready and self._restart_attempts < _MAX_RESTART_ATTEMPTS:
            self._restart_attempts += 1
            self._restarting = True
            delay_ms = 1000 * (2 ** (self._restart_attempts - 1))
            self._restart_timer.start(delay_ms)
            return

        detail = self._stderr_tail[-1] if self._stderr_tail else f"exit code {exit_code}"
        self._want_running = False
        self.serverError.emit(tr("GEHi service error: {error}", error=detail))


def ensure_executable(path: str) -> None:
    """Restores Unix executable mode bits when QGIS `Install from ZIP` strips them on macOS/Linux."""
    if sys.platform == "win32":
        return
    p = Path(path)
    if not p.is_file() or os.access(str(p), os.X_OK):
        return
    try:
        cur_mode = p.stat().st_mode
        p.chmod(cur_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    except OSError:
        pass


def is_executable_file(path: str) -> bool:
    p = Path(path)
    return p.is_file() and (sys.platform == "win32" or os.access(str(p), os.X_OK))
