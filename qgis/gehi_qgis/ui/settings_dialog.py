"""Native 3-tab GEHi Settings dialog (Imagery & Matching, Network & Cache, Service & Binary).

Pure Qt5/Qt6 widgets using active QPalette and QApplication font with zero third-party
dependencies and zero hardcoded colors or decorative symbols.
"""

from __future__ import annotations

import json
import sys
from typing import Any

from qgis.PyQt.QtCore import QSettings, QUrl, pyqtSignal
from qgis.PyQt.QtNetwork import QNetworkAccessManager, QNetworkReply, QNetworkRequest
from qgis.PyQt.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QDoubleSpinBox,
    QFileDialog,
    QFormLayout,
    QGroupBox,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QPlainTextEdit,
    QPushButton,
    QSpinBox,
    QTabWidget,
    QVBoxLayout,
    QWidget,
)

from ..compat import (
    KnownHeaders,
    NetworkAttribute,
    NetworkError,
    TextInteractionFlag,
    configure_loopback_nam,
    exec_dialog,
    monospace_font,
)
from ..core.binary_downloader import BinaryDownloadDialog
from ..core.server_manager import (
    discover_gehi_binary,
    get_configured_binary_path,
    set_configured_binary_path,
)
from ..core.state import PluginState, ServerInfo
from ..i18n import tr

SETTINGS_PREFIX: str = "gehi/settings"

MATCH_POLICIES: tuple[tuple[str, str], ...] = (
    ("on_or_before", "On or before"),
    ("exact", "Exact date only"),
    ("closest", "Closest date"),
    ("on_or_after", "On or after"),
)

PROXY_MODES: tuple[tuple[str, str], ...] = (
    ("system", "System proxy (default)"),
    ("direct", "Direct (no proxy)"),
    ("custom", "Custom proxy list"),
)

CACHE_MODES: tuple[tuple[str, str], ...] = (
    ("full", "Full (metadata and tiles)"),
    ("meta", "Metadata only"),
    ("off", "Off"),
)


def _scoped(owner: Any, scope_name: str, member: str) -> Any:
    scope = getattr(owner, scope_name, None)
    if scope is not None and hasattr(scope, member):
        return getattr(scope, member)
    return getattr(owner, member)


def _as_bool(value: Any, default: bool) -> bool:
    if value is None:
        return default
    if isinstance(value, bool):
        return value
    text = str(value).strip().lower()
    if text in ("1", "true", "yes", "on"):
        return True
    if text in ("0", "false", "no", "off"):
        return False
    return default


def _as_int(value: Any, default: int) -> int:
    try:
        return int(value)
    except Exception:
        return default


def _as_float(value: Any, default: float) -> float:
    try:
        return float(value)
    except Exception:
        return default


def parse_proxy_lines(raw_text: str) -> list[str]:
    """Parses newline-separated proxy URLs, stripping whitespace and ignoring `#` comments."""
    proxies: list[str] = []
    for raw_line in raw_text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        proxies.append(line)
    return proxies


def build_server_config_payload(
    *,
    proxy_mode: str,
    custom_proxies_text: str = "",
    include_direct: bool = False,
    connections: int = 2,
    cache_mode: str = "full",
    cache_dir: str = "",
    max_cache_gb: float = 2.0,
    timeout_secs: int | None = None,
) -> dict[str, Any]:
    """Builds a valid `POST /api/config` JSON payload adhering to server constraints.

    Specifically guarantees `no_proxy=True` is never sent alongside non-empty `proxies`.
    """
    payload: dict[str, Any] = {
        "connections": max(1, min(16, int(connections))),
        "cache_mode": cache_mode if cache_mode in ("full", "meta", "off") else "full",
        "max_cache_gb": round(max(0.5, min(100.0, float(max_cache_gb))), 2),
    }
    clean_dir = cache_dir.strip()
    if clean_dir:
        payload["cache_dir"] = clean_dir
    if timeout_secs is not None and int(timeout_secs) >= 1:
        payload["timeout_secs"] = int(timeout_secs)

    mode = proxy_mode.strip().lower()
    if mode == "direct":
        payload["no_proxy"] = True
    elif mode == "custom":
        payload["no_proxy"] = False
        payload["proxies"] = parse_proxy_lines(custom_proxies_text)
        payload["include_direct"] = bool(include_direct)
    else:
        # System proxy (default)
        payload["no_proxy"] = False
        payload["proxies"] = []

    return payload


def summarize_metrics(payload: dict[str, Any]) -> dict[str, str]:
    """Safely extracts human-readable service telemetry from `GET /api/metrics`."""
    server_sec = payload.get("server")
    server = server_sec if isinstance(server_sec, dict) else payload
    engine_sec = payload.get("engine")
    engine = engine_sec if isinstance(engine_sec, dict) else payload

    l1_hits = server.get("tile_l1_hits", payload.get("l1_rendered_hits"))
    l1_misses = server.get("tile_l1_misses", payload.get("l1_rendered_misses"))
    l1_entries = server.get("rendered_l1_entries", payload.get("l1_rendered_entries"))
    if l1_hits is not None or l1_misses is not None:
        h = int(l1_hits or 0)
        m = int(l1_misses or 0)
        total = h + m
        rate_str = f" ({(h * 100.0 / total):.0f}%)" if total > 0 else ""
        entries_str = f", {int(l1_entries)} entries" if l1_entries is not None else ""
        l1_text = f"{h} / {m}{rate_str}{entries_str}"
    else:
        l1_text = "--"

    egresses = engine.get("egress")
    if not isinstance(egresses, list):
        egresses = payload.get("egresses")

    windows: list[str] = []
    throttle_total = 0
    net_err_total = 0
    has_egress_stats = False
    if isinstance(egresses, list) and egresses:
        for eg in egresses:
            if not isinstance(eg, dict):
                continue
            has_egress_stats = True
            if eg.get("window") is not None:
                windows.append(str(int(eg["window"])))
            throttle_total += int(eg.get("throttle_events", 0) or 0)
            net_err_total += int(eg.get("network_error_events", 0) or 0)

    if windows:
        aimd_text = ", ".join(windows)
        if len(windows) > 1:
            aimd_text = f"{aimd_text} ({len(windows)} egresses)"
    elif payload.get("aimd_window") is not None:
        aimd_text = str(payload.get("aimd_window"))
    else:
        aimd_text = "--"

    if has_egress_stats:
        events_text = f"{throttle_total} / {net_err_total}"
    elif (
        payload.get("throttle_events") is not None
        or payload.get("network_error_events") is not None
    ):
        t_ev = int(payload.get("throttle_events", 0) or 0)
        n_ev = int(payload.get("network_error_events", 0) or 0)
        events_text = f"{t_ev} / {n_ev}"
    else:
        events_text = "--"

    return {
        "l1_hits_misses": l1_text,
        "aimd_window": aimd_text,
        "throttle_errors": events_text,
    }


def _extract_error_detail(raw: bytes, fallback: str) -> str:
    try:
        data = json.loads(raw.decode("utf-8"))
        if isinstance(data, dict):
            for key in ("error", "message", "detail"):
                val = data.get(key)
                if isinstance(val, str) and val.strip():
                    return val.strip()
    except Exception:
        pass
    return fallback


class SettingsDialog(QDialog):
    """Native 3-tab settings dialog for GEHi imagery, network/cache, and service management."""

    imagerySettingsApplied = pyqtSignal(dict)
    configUpdated = pyqtSignal()
    cacheCleared = pyqtSignal(str)
    restartServerRequested = pyqtSignal()
    binaryPathChanged = pyqtSignal(str)

    def __init__(
        self,
        state: PluginState,
        server_info: ServerInfo | None,
        parent: QWidget | None = None,
    ) -> None:
        super().__init__(parent)
        self._state = state
        self._server_info = server_info
        self._nam = configure_loopback_nam(QNetworkAccessManager(self))
        self._active_replies: set[QNetworkReply] = set()
        self._initial_binary_path = get_configured_binary_path()

        self.setWindowTitle(tr("GEHi Settings"))
        self.setMinimumWidth(540)

        self._build_ui()
        self._load_persisted_settings()
        self.update_server_info(server_info)
        if server_info is not None:
            self._refresh_metrics()

    def _build_ui(self) -> None:
        root = QVBoxLayout(self)
        root.setSpacing(10)

        self._tabs = QTabWidget(self)
        self._tabs.addTab(self._build_imagery_tab(), tr("Imagery & Matching"))
        self._tabs.addTab(self._build_network_tab(), tr("Network & Cache"))
        self._tabs.addTab(self._build_service_tab(), tr("Service & Binary"))
        root.addWidget(self._tabs)

        std_ok = _scoped(QDialogButtonBox, "StandardButton", "Ok")
        std_apply = _scoped(QDialogButtonBox, "StandardButton", "Apply")
        std_cancel = _scoped(QDialogButtonBox, "StandardButton", "Cancel")

        self._button_box = QDialogButtonBox(std_ok | std_apply | std_cancel, self)
        self._button_box.accepted.connect(self._on_ok_clicked)
        self._button_box.rejected.connect(self.reject)
        apply_btn = self._button_box.button(std_apply)
        if apply_btn is not None:
            apply_btn.clicked.connect(self._on_apply_clicked)
        root.addWidget(self._button_box)

    def _build_imagery_tab(self) -> QWidget:
        tab = QWidget(self)
        outer = QVBoxLayout(tab)
        outer.setSpacing(10)

        form = QFormLayout()
        form.setSpacing(8)

        self._policy_combo = QComboBox(tab)
        self._policy_combo.addItem(tr("On or before"), "on_or_before")
        self._policy_combo.addItem(tr("Exact date only"), "exact")
        self._policy_combo.addItem(tr("Closest date"), "closest")
        self._policy_combo.addItem(tr("On or after"), "on_or_after")
        form.addRow(tr("Match policy"), self._policy_combo)

        self._fallback_spin = QSpinBox(tab)
        self._fallback_spin.setRange(0, 8)
        form.addRow(tr("Max zoom fallback"), self._fallback_spin)

        self._default_fallback_chk = QCheckBox(
            tr("Allow default base layer fallback"),
            tab,
        )
        form.addRow("", self._default_fallback_chk)

        self._provider_inc_edit = QLineEdit(tab)
        self._provider_inc_edit.setPlaceholderText("Maxar|Airbus")
        form.addRow(tr("Provider include regex"), self._provider_inc_edit)

        self._provider_exc_edit = QLineEdit(tab)
        self._provider_exc_edit.setPlaceholderText("Landsat")
        form.addRow(tr("Provider exclude regex"), self._provider_exc_edit)

        self._quality_spin = QSpinBox(tab)
        self._quality_spin.setRange(40, 100)
        self._quality_spin.setSuffix("%")
        form.addRow(tr("JPEG quality"), self._quality_spin)

        outer.addLayout(form)
        outer.addStretch(1)
        return tab

    def _build_network_tab(self) -> QWidget:
        tab = QWidget(self)
        outer = QVBoxLayout(tab)
        outer.setSpacing(10)

        proxy_group = QGroupBox(tr("Network & Proxy"), tab)
        proxy_form = QFormLayout(proxy_group)
        proxy_form.setSpacing(8)

        self._proxy_mode_combo = QComboBox(proxy_group)
        self._proxy_mode_combo.addItem(tr("System proxy (default)"), "system")
        self._proxy_mode_combo.addItem(tr("Direct (no proxy)"), "direct")
        self._proxy_mode_combo.addItem(tr("Custom proxy list"), "custom")
        self._proxy_mode_combo.currentIndexChanged.connect(self._on_proxy_mode_changed)
        proxy_form.addRow(tr("Proxy mode"), self._proxy_mode_combo)

        self._custom_proxies_edit = QPlainTextEdit(proxy_group)
        self._custom_proxies_edit.setPlaceholderText("http://127.0.0.1:10808")
        self._custom_proxies_edit.setFixedHeight(72)
        self._custom_proxies_edit.setFont(monospace_font(self.font()))
        proxy_form.addRow(tr("Custom proxies"), self._custom_proxies_edit)

        self._include_direct_chk = QCheckBox(tr("Include direct connection"), proxy_group)
        proxy_form.addRow("", self._include_direct_chk)

        self._connections_spin = QSpinBox(proxy_group)
        self._connections_spin.setRange(1, 16)
        self._connections_spin.setValue(2)
        proxy_form.addRow(tr("Connections per egress"), self._connections_spin)

        outer.addWidget(proxy_group)

        cache_group = QGroupBox(tr("Cache"), tab)
        cache_form = QFormLayout(cache_group)
        cache_form.setSpacing(8)

        self._cache_mode_combo = QComboBox(cache_group)
        self._cache_mode_combo.addItem(tr("Full (metadata and tiles)"), "full")
        self._cache_mode_combo.addItem(tr("Metadata only"), "meta")
        self._cache_mode_combo.addItem(tr("Off"), "off")
        cache_form.addRow(tr("Cache mode"), self._cache_mode_combo)

        dir_row = QHBoxLayout()
        dir_row.setSpacing(6)
        self._cache_dir_edit = QLineEdit(cache_group)
        self._cache_dir_edit.setPlaceholderText(tr("Server default"))
        self._cache_dir_browse_btn = QPushButton(tr("Browse..."), cache_group)
        self._cache_dir_browse_btn.clicked.connect(self._browse_cache_dir)
        dir_row.addWidget(self._cache_dir_edit, 1)
        dir_row.addWidget(self._cache_dir_browse_btn)
        cache_form.addRow(tr("Cache directory"), dir_row)

        self._max_cache_spin = QDoubleSpinBox(cache_group)
        self._max_cache_spin.setRange(0.5, 100.0)
        self._max_cache_spin.setDecimals(1)
        self._max_cache_spin.setSingleStep(0.5)
        self._max_cache_spin.setValue(2.0)
        self._max_cache_spin.setSuffix(" GiB")
        cache_form.addRow(tr("Max cache size"), self._max_cache_spin)

        clear_row = QHBoxLayout()
        clear_row.setSpacing(6)
        self._clear_tiles_btn = QPushButton(tr("Clear Tile Cache"), cache_group)
        self._clear_tiles_btn.clicked.connect(lambda: self._clear_cache("tiles"))
        self._clear_meta_btn = QPushButton(tr("Clear Metadata Cache"), cache_group)
        self._clear_meta_btn.clicked.connect(lambda: self._clear_cache("meta"))
        self._clear_all_btn = QPushButton(tr("Clear All Cache"), cache_group)
        self._clear_all_btn.clicked.connect(lambda: self._clear_cache("all"))
        clear_row.addWidget(self._clear_tiles_btn)
        clear_row.addWidget(self._clear_meta_btn)
        clear_row.addWidget(self._clear_all_btn)
        cache_form.addRow(tr("Cache maintenance"), clear_row)

        outer.addWidget(cache_group)

        apply_row = QHBoxLayout()
        apply_row.setSpacing(8)
        self._apply_server_cfg_btn = QPushButton(tr("Apply Server Config"), tab)
        self._apply_server_cfg_btn.clicked.connect(self._apply_server_config)
        self._network_status_label = QLabel("", tab)
        self._network_status_label.setWordWrap(True)
        apply_row.addWidget(self._apply_server_cfg_btn)
        apply_row.addWidget(self._network_status_label, 1)
        outer.addLayout(apply_row)
        outer.addStretch(1)
        return tab

    def _build_service_tab(self) -> QWidget:
        tab = QWidget(self)
        outer = QVBoxLayout(tab)
        outer.setSpacing(10)

        svc_group = QGroupBox(tr("Local GEHi Service"), tab)
        svc_vbox = QVBoxLayout(svc_group)
        svc_vbox.setSpacing(8)

        form = QFormLayout()
        form.setSpacing(6)

        self._url_label = self._make_readonly_label(svc_group, mono=True)
        self._pid_label = self._make_readonly_label(svc_group, mono=True)
        self._version_label = self._make_readonly_label(svc_group, mono=True)
        self._l1_label = self._make_readonly_label(svc_group, mono=True)
        self._aimd_label = self._make_readonly_label(svc_group, mono=True)
        self._events_label = self._make_readonly_label(svc_group, mono=True)

        form.addRow(tr("Server URL"), self._url_label)
        form.addRow(tr("PID"), self._pid_label)
        form.addRow(tr("GEHi Version"), self._version_label)
        form.addRow(tr("L1 Cache Hits / Misses"), self._l1_label)
        form.addRow(tr("AIMD Concurrency Window"), self._aimd_label)
        form.addRow(tr("Throttle / Error Events"), self._events_label)
        svc_vbox.addLayout(form)

        svc_btn_row = QHBoxLayout()
        svc_btn_row.setSpacing(8)
        self._refresh_metrics_btn = QPushButton(tr("Refresh Metrics"), svc_group)
        self._refresh_metrics_btn.clicked.connect(self._refresh_metrics)
        self._restart_service_btn = QPushButton(tr("Restart Service"), svc_group)
        self._restart_service_btn.clicked.connect(self._on_restart_requested)
        self._service_status_label = QLabel("", svc_group)
        self._service_status_label.setWordWrap(True)
        svc_btn_row.addWidget(self._refresh_metrics_btn)
        svc_btn_row.addWidget(self._restart_service_btn)
        svc_btn_row.addWidget(self._service_status_label, 1)
        svc_vbox.addLayout(svc_btn_row)

        outer.addWidget(svc_group)

        bin_group = QGroupBox(tr("GEHi Binary"), tab)
        bin_form = QFormLayout(bin_group)
        bin_form.setSpacing(8)

        bin_row = QHBoxLayout()
        bin_row.setSpacing(6)
        self._binary_path_edit = QLineEdit(bin_group)
        self._binary_path_edit.setFont(monospace_font(self.font()))
        discovered = discover_gehi_binary(custom_path=self._initial_binary_path or None)
        if discovered:
            self._binary_path_edit.setPlaceholderText(discovered)
        else:
            self._binary_path_edit.setPlaceholderText(tr("Auto-detect"))

        self._binary_browse_btn = QPushButton(tr("Browse..."), bin_group)
        self._binary_browse_btn.clicked.connect(self._browse_binary)
        bin_row.addWidget(self._binary_path_edit, 1)
        bin_row.addWidget(self._binary_browse_btn)
        bin_form.addRow(tr("Binary path"), bin_row)

        dl_row = QHBoxLayout()
        self._download_bin_btn = QPushButton(tr("Download / Update Binary..."), bin_group)
        self._download_bin_btn.clicked.connect(self._open_binary_downloader)
        dl_row.addWidget(self._download_bin_btn)
        dl_row.addStretch(1)
        bin_form.addRow("", dl_row)

        outer.addWidget(bin_group)
        outer.addStretch(1)
        return tab

    def _make_readonly_label(self, parent: QWidget, *, mono: bool = False) -> QLabel:
        lbl = QLabel("--", parent)
        lbl.setTextInteractionFlags(TextInteractionFlag.TextSelectableByMouse)
        if mono:
            lbl.setFont(monospace_font(self.font()))
        return lbl

    def _select_combo_data(self, combo: QComboBox, value: str, fallback_index: int = 0) -> None:
        idx = combo.findData(value)
        combo.setCurrentIndex(idx if idx >= 0 else fallback_index)

    def _load_persisted_settings(self) -> None:
        qs = QSettings()

        # Tab 1: Imagery & Matching (state values as defaults, regexes persisted in QSettings)
        policy = str(qs.value(f"{SETTINGS_PREFIX}/policy", self._state.policy) or self._state.policy)
        self._select_combo_data(self._policy_combo, policy)
        self._fallback_spin.setValue(
            max(0, min(8, _as_int(qs.value(f"{SETTINGS_PREFIX}/fallback"), self._state.fallback)))
        )
        self._default_fallback_chk.setChecked(
            _as_bool(
                qs.value(f"{SETTINGS_PREFIX}/default_fallback"),
                self._state.default_fallback,
            )
        )
        self._provider_inc_edit.setText(
            str(qs.value(f"{SETTINGS_PREFIX}/provider_inc", "") or "").strip()
        )
        self._provider_exc_edit.setText(
            str(qs.value(f"{SETTINGS_PREFIX}/provider_exc", "") or "").strip()
        )
        self._quality_spin.setValue(
            max(
                40,
                min(100, _as_int(qs.value(f"{SETTINGS_PREFIX}/quality"), self._state.quality)),
            )
        )

        # Tab 2: Network & Cache
        proxy_mode = str(qs.value(f"{SETTINGS_PREFIX}/proxy_mode", "system") or "system").strip()
        self._select_combo_data(self._proxy_mode_combo, proxy_mode)
        self._custom_proxies_edit.setPlainText(
            str(qs.value(f"{SETTINGS_PREFIX}/custom_proxies", "") or "")
        )
        self._include_direct_chk.setChecked(
            _as_bool(qs.value(f"{SETTINGS_PREFIX}/include_direct"), False)
        )
        self._connections_spin.setValue(
            max(1, min(16, _as_int(qs.value(f"{SETTINGS_PREFIX}/connections"), 2)))
        )

        cache_mode = str(qs.value(f"{SETTINGS_PREFIX}/cache_mode", "full") or "full").strip()
        self._select_combo_data(self._cache_mode_combo, cache_mode)
        self._cache_dir_edit.setText(
            str(qs.value(f"{SETTINGS_PREFIX}/cache_dir", "") or "").strip()
        )
        self._max_cache_spin.setValue(
            max(0.5, min(100.0, _as_float(qs.value(f"{SETTINGS_PREFIX}/max_cache_gb"), 2.0)))
        )

        # Tab 3: Binary path
        self._binary_path_edit.setText(self._initial_binary_path)
        self._on_proxy_mode_changed()

    def _save_persisted_settings(self) -> None:
        qs = QSettings()
        qs.setValue(f"{SETTINGS_PREFIX}/policy", str(self._policy_combo.currentData()))
        qs.setValue(f"{SETTINGS_PREFIX}/fallback", int(self._fallback_spin.value()))
        qs.setValue(
            f"{SETTINGS_PREFIX}/default_fallback",
            bool(self._default_fallback_chk.isChecked()),
        )
        qs.setValue(f"{SETTINGS_PREFIX}/provider_inc", self._provider_inc_edit.text().strip())
        qs.setValue(f"{SETTINGS_PREFIX}/provider_exc", self._provider_exc_edit.text().strip())
        qs.setValue(f"{SETTINGS_PREFIX}/quality", int(self._quality_spin.value()))

        qs.setValue(f"{SETTINGS_PREFIX}/proxy_mode", str(self._proxy_mode_combo.currentData()))
        qs.setValue(f"{SETTINGS_PREFIX}/custom_proxies", self._custom_proxies_edit.toPlainText())
        qs.setValue(
            f"{SETTINGS_PREFIX}/include_direct",
            bool(self._include_direct_chk.isChecked()),
        )
        qs.setValue(f"{SETTINGS_PREFIX}/connections", int(self._connections_spin.value()))
        qs.setValue(f"{SETTINGS_PREFIX}/cache_mode", str(self._cache_mode_combo.currentData()))
        qs.setValue(f"{SETTINGS_PREFIX}/cache_dir", self._cache_dir_edit.text().strip())
        qs.setValue(f"{SETTINGS_PREFIX}/max_cache_gb", float(self._max_cache_spin.value()))

    def update_server_info(self, server_info: ServerInfo | None) -> None:
        """Refreshes displayed service status fields when server state changes."""
        self._server_info = server_info
        running = server_info is not None
        if server_info is not None:
            self._url_label.setText(server_info.url)
            self._pid_label.setText(str(server_info.pid) if server_info.pid else "--")
            self._version_label.setText(server_info.gehi_version or "--")
        else:
            self._url_label.setText(tr("Not running"))
            self._pid_label.setText("--")
            self._version_label.setText("--")
            self._l1_label.setText("--")
            self._aimd_label.setText("--")
            self._events_label.setText("--")

        self._refresh_metrics_btn.setEnabled(running)
        self._clear_tiles_btn.setEnabled(running)
        self._clear_meta_btn.setEnabled(running)
        self._clear_all_btn.setEnabled(running)

    def _on_proxy_mode_changed(self, _index: int = 0) -> None:
        is_custom = self._proxy_mode_combo.currentData() == "custom"
        self._custom_proxies_edit.setEnabled(is_custom)
        self._include_direct_chk.setEnabled(is_custom)

    def _make_request(self, path: str) -> QNetworkRequest | None:
        if self._server_info is None:
            return None
        req = QNetworkRequest(QUrl(f"{self._server_info.url}{path}"))
        if self._server_info.token:
            req.setRawHeader(b"X-GEHi-Token", self._server_info.token.encode("utf-8"))
        if hasattr(req, "setTransferTimeout"):
            req.setTransferTimeout(15_000)
        return req

    def _track_reply(self, reply: QNetworkReply) -> None:
        self._active_replies.add(reply)

    def _release_reply(self, reply: QNetworkReply) -> None:
        self._active_replies.discard(reply)
        reply.deleteLater()

    def _abort_active_replies(self) -> None:
        for reply in list(self._active_replies):
            self._active_replies.discard(reply)
            try:
                reply.abort()
            except Exception:
                pass
            reply.deleteLater()

    def _apply_server_config(self) -> None:
        self._save_persisted_settings()
        req = self._make_request("/api/config")
        if req is None:
            self._network_status_label.setText(
                tr("Settings saved; local service is not running.")
            )
            return

        payload = build_server_config_payload(
            proxy_mode=str(self._proxy_mode_combo.currentData() or "system"),
            custom_proxies_text=self._custom_proxies_edit.toPlainText(),
            include_direct=self._include_direct_chk.isChecked(),
            connections=self._connections_spin.value(),
            cache_mode=str(self._cache_mode_combo.currentData() or "full"),
            cache_dir=self._cache_dir_edit.text(),
            max_cache_gb=self._max_cache_spin.value(),
        )
        req.setHeader(KnownHeaders.ContentTypeHeader, "application/json")
        body = json.dumps(payload, separators=(",", ":")).encode("utf-8")

        self._apply_server_cfg_btn.setEnabled(False)
        self._network_status_label.setText(tr("Applying server configuration..."))
        reply = self._nam.post(req, body)
        self._track_reply(reply)
        reply.finished.connect(lambda r=reply: self._on_config_finished(r))

    def _on_config_finished(self, reply: QNetworkReply) -> None:
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        self._release_reply(reply)
        self._apply_server_cfg_btn.setEnabled(True)

        if err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError or (http_status and http_status >= 400):
            detail = _extract_error_detail(
                raw, f"HTTP {http_status}" if http_status >= 400 else err_str
            )
            self._network_status_label.setText(
                tr("Failed to update server config: {error}", error=detail)
            )
            return

        self._network_status_label.setText(tr("Server configuration updated."))
        self.configUpdated.emit()
        self._refresh_metrics()

    def _clear_cache(self, scope: str) -> None:
        req = self._make_request("/api/cache/clear")
        if req is None:
            self._network_status_label.setText(tr("Local service is not running."))
            return

        req.setHeader(KnownHeaders.ContentTypeHeader, "application/json")
        body = json.dumps({"scope": scope}, separators=(",", ":")).encode("utf-8")
        self._network_status_label.setText(tr("Clearing cache ({scope})...", scope=scope))
        reply = self._nam.post(req, body)
        self._track_reply(reply)
        reply.finished.connect(lambda r=reply, s=scope: self._on_cache_clear_finished(r, s))

    def _on_cache_clear_finished(self, reply: QNetworkReply, scope: str) -> None:
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        self._release_reply(reply)

        if err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError or (http_status and http_status >= 400):
            detail = _extract_error_detail(
                raw, f"HTTP {http_status}" if http_status >= 400 else err_str
            )
            self._network_status_label.setText(
                tr("Cache clear failed: {error}", error=detail)
            )
            return

        self._network_status_label.setText(tr("Cache cleared ({scope}).", scope=scope))
        self.cacheCleared.emit(scope)
        self._refresh_metrics()

    def _refresh_metrics(self) -> None:
        req = self._make_request("/api/metrics")
        if req is None:
            self._service_status_label.setText(tr("Local service is not running."))
            return

        self._service_status_label.setText(tr("Refreshing metrics..."))
        reply = self._nam.get(req)
        self._track_reply(reply)
        reply.finished.connect(lambda r=reply: self._on_metrics_finished(r))

    def _on_metrics_finished(self, reply: QNetworkReply) -> None:
        err = reply.error()
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        self._release_reply(reply)

        if err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError:
            self._service_status_label.setText(
                tr("Metrics request failed: {error}", error=err_str)
            )
            return

        try:
            payload = json.loads(raw.decode("utf-8"))
            if not isinstance(payload, dict):
                raise ValueError("Unexpected metrics payload")
            summary = summarize_metrics(payload)
            self._l1_label.setText(summary["l1_hits_misses"])
            self._aimd_label.setText(summary["aimd_window"])
            self._events_label.setText(summary["throttle_errors"])
            self._service_status_label.setText(tr("Metrics updated."))
        except Exception as exc:
            self._service_status_label.setText(
                tr("Failed to parse metrics: {error}", error=str(exc))
            )

    def _browse_cache_dir(self) -> None:
        chosen = QFileDialog.getExistingDirectory(
            self,
            tr("Select cache directory"),
            self._cache_dir_edit.text().strip(),
        )
        if chosen:
            self._cache_dir_edit.setText(chosen)

    def _browse_binary(self) -> None:
        file_filter = "Executables (*.exe);;All files (*)" if sys.platform == "win32" else "All files (*)"
        chosen, _ = QFileDialog.getOpenFileName(
            self,
            tr("Select gehi executable"),
            self._binary_path_edit.text().strip(),
            file_filter,
        )
        if chosen:
            self._binary_path_edit.setText(chosen)

    def _open_binary_downloader(self) -> None:
        dlg = BinaryDownloadDialog(self)
        dlg.binaryInstalled.connect(self._on_binary_installed)
        exec_dialog(dlg)

    def _on_binary_installed(self, path: str) -> None:
        self._binary_path_edit.setText(path)
        self._initial_binary_path = path
        set_configured_binary_path(path)
        self.binaryPathChanged.emit(path)
        self._service_status_label.setText(tr("Binary updated. Restart service to activate."))

    def _on_restart_requested(self) -> None:
        self._commit_binary_path_if_changed()
        self._service_status_label.setText(tr("Restart requested..."))
        self.restartServerRequested.emit()

    def _commit_binary_path_if_changed(self) -> None:
        new_path = self._binary_path_edit.text().strip()
        if new_path != self._initial_binary_path:
            self._initial_binary_path = new_path
            set_configured_binary_path(new_path)
            self.binaryPathChanged.emit(new_path)

    def _collect_imagery_settings(self) -> dict[str, Any]:
        return {
            "policy": str(self._policy_combo.currentData() or "on_or_before"),
            "fallback": int(self._fallback_spin.value()),
            "default_fallback": bool(self._default_fallback_chk.isChecked()),
            "provider_inc": self._provider_inc_edit.text().strip(),
            "provider_exc": self._provider_exc_edit.text().strip(),
            "quality": int(self._quality_spin.value()),
        }

    def _apply_local_and_imagery(self) -> None:
        self._save_persisted_settings()
        self._commit_binary_path_if_changed()
        self.imagerySettingsApplied.emit(self._collect_imagery_settings())

    def _on_apply_clicked(self) -> None:
        self._apply_local_and_imagery()

    def _on_ok_clicked(self) -> None:
        self._apply_local_and_imagery()
        self.accept()

    def reject(self) -> None:
        self._abort_active_replies()
        super().reject()

    def closeEvent(self, event: Any) -> None:  # noqa: N802
        self._abort_active_replies()
        super().closeEvent(event)
