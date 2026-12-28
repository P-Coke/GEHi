"""Main QGIS plugin controller wiring toolbar, menu, HUD, Identify tool/dock, and server lifecycle."""

from __future__ import annotations

from typing import Any

from qgis.PyQt.QtCore import QObject, QTimer
from qgis.PyQt.QtGui import QKeySequence
from qgis.PyQt.QtWidgets import QFileDialog, QHBoxLayout, QMessageBox, QToolBar, QWidget

from .compat import (
    DockWidgetArea,
    QAction,
    SizePolicy,
    is_qt_alive,
    load_icon,
    make_size_policy,
)
from .core.api_client import GehiApiClient
from .core.binary_downloader import BinaryDownloadDialog
from .core.layer_controller import LayerController, source_display_label
from .core.qa_layer import build_qa_memory_layer, find_qa_layers, remove_qa_layers
from .core.server_manager import (
    ServerManager,
    get_configured_binary_path,
    set_configured_binary_path,
)
from .core.state import IdentifyResult, LayerSpec, PluginState, PointDatesResult, ServerInfo
from .i18n import set_language_mode, tr
from .processing.provider import GehiProcessingProvider
from .tools.identify_tool import TileIdentifyTool
from .tools.swipe_tool import SwipeController, format_swipe_badge
from .ui.export_dialog import ExportDialog
from .ui.identify_dock import IdentifyDock
from .ui.settings_dialog import SettingsDialog
from .ui.timeline_hud import TimelineHud

try:
    from qgis.core import Qgis, QgsApplication, QgsProject
except Exception:  # pragma: no cover
    Qgis = None  # type: ignore[assignment]
    QgsApplication = None  # type: ignore[assignment]
    QgsProject = None  # type: ignore[assignment]

_METRICS_POLL_MS = 10_000


class GehiPlugin(QObject):
    """GEHi Historical Imagery plugin controller for QGIS 3.40 - 4.0+."""

    def __init__(self, iface: Any) -> None:
        super().__init__()
        self.iface = iface
        self.state = PluginState(self)
        self.server = ServerManager(self)
        self.api = GehiApiClient(self)
        self.layers: LayerController | None = None
        self.hud: TimelineHud | None = None
        self.dock_toolbar: QToolBar | None = None
        self._dock_host: QWidget | None = None
        self._dock_host_layout: QHBoxLayout | None = None
        self._dock_widget_action: Any | None = None
        self.identify_tool: TileIdentifyTool | None = None
        self.identify_dock: IdentifyDock | None = None
        self.swipe_controller: SwipeController | None = None
        self._swipe_layer_b: Any | None = None
        self._swipe_spec_b: LayerSpec | None = None
        self.processing_provider: GehiProcessingProvider | None = None
        self._settings_dialog: SettingsDialog | None = None
        self._export_dialog: ExportDialog | None = None

        self._toolbar: QToolBar | None = None
        self._action_toggle_hud: Any | None = None
        self._action_identify: Any | None = None
        self._action_export: Any | None = None
        self._action_settings: Any | None = None
        self._action_stop_remove: Any | None = None
        self._menu_name: str = tr("GEHi")

        self._pending_show_hud: bool = False
        self._pending_activate_identify: bool = False
        self._pending_open_export: bool = False
        self._pending_project_reconnect: bool = False
        self._last_identify_click: tuple[float, float, int] | None = None
        self._last_identify_result: IdentifyResult | None = None

        self._metrics_timer = QTimer(self)
        self._metrics_timer.setInterval(_METRICS_POLL_MS)
        self._metrics_timer.timeout.connect(self._poll_metrics)

    def initGui(self) -> None:  # noqa: N802
        """Registers minimal 2-button toolbar, Web menu entries, shortcuts, and project hooks.

        Note: Does NOT spawn `gehi serve` on startup (strict lazy launch).
        """
        self.layers = LayerController(self.iface, self.state, self.api, self)
        self.identify_tool = TileIdentifyTool(self.iface, self.state, self.layers)
        canvas = self.iface.mapCanvas()
        if canvas is not None:
            self.swipe_controller = SwipeController(canvas, self)
            self.swipe_controller.activeChanged.connect(self._on_swipe_active_changed)
            canvas.renderComplete.connect(self._on_canvas_render_complete_for_timelapse)

        # Register QGIS Processing provider (4 algorithms)
        if QgsApplication is not None and hasattr(QgsApplication, "processingRegistry"):
            registry = QgsApplication.processingRegistry()
            if registry is not None:
                self.processing_provider = GehiProcessingProvider(lambda: self.server.server_info)
                registry.addProvider(self.processing_provider)

        # Toolbar: strictly 2 icon-only buttons
        self._toolbar = self.iface.addToolBar("GEHi")
        self._toolbar.setObjectName("GehiMainToolBar")

        self._action_toggle_hud = QAction(
            load_icon("gehi_main.svg"),
            tr("GEHi Historical Imagery"),
            self.iface.mainWindow(),
        )
        self._action_toggle_hud.setCheckable(True)
        self._action_toggle_hud.setShortcut(QKeySequence("Ctrl+Alt+G"))
        self._action_toggle_hud.setToolTip(
            tr("Toggle GEHi Historical Imagery timeline (Ctrl+Alt+G)")
        )
        self._action_toggle_hud.toggled.connect(self._on_hud_action_toggled)
        self._toolbar.addAction(self._action_toggle_hud)

        self._action_identify = QAction(
            load_icon("gehi_identify.svg", ("mActionIdentify.svg",)),
            tr("GEHi Tile Identify"),
            self.iface.mainWindow(),
        )
        self._action_identify.setCheckable(True)
        self._action_identify.setToolTip(tr("Identify imagery tile metadata on map canvas"))
        self._action_identify.toggled.connect(self._on_identify_action_toggled)
        self._toolbar.addAction(self._action_identify)

        # Menu entries under Web -> GEHi
        self._action_export = QAction(
            load_icon("gehi_export.svg", ("mActionFileSaveAs.svg",)),
            tr("Quick export imagery..."),
            self.iface.mainWindow(),
        )
        self._action_export.triggered.connect(self._open_export_dialog)

        self._action_settings = QAction(
            load_icon("gehi_menu.svg", ("mActionOptions.svg",)),
            tr("Settings and diagnostics..."),
            self.iface.mainWindow(),
        )
        self._action_settings.triggered.connect(self._open_settings_dialog)

        self._action_stop_remove = QAction(
            tr("Remove GEHi layer and stop service"),
            self.iface.mainWindow(),
        )
        self._action_stop_remove.triggered.connect(self._stop_service_and_remove_layer)

        self.iface.addPluginToWebMenu(self._menu_name, self._action_toggle_hud)
        self.iface.addPluginToWebMenu(self._menu_name, self._action_identify)
        self.iface.addPluginToWebMenu(self._menu_name, self._action_export)
        self.iface.addPluginToWebMenu(self._menu_name, self._action_settings)
        self.iface.addPluginToWebMenu(self._menu_name, self._action_stop_remove)

        # Wire signals
        self.server.serverReady.connect(self._on_server_ready)
        self.server.serverRestarted.connect(self._on_server_restarted)
        self.server.serverStopped.connect(self._on_server_stopped)
        self.server.serverError.connect(self._on_server_error)
        self.server.binaryMissing.connect(self._on_binary_missing)

        self.api.datesReady.connect(self._on_dates_ready)
        self.api.datesBudgetExceeded.connect(self._on_dates_budget_exceeded)
        self.api.datesFailed.connect(self._on_dates_failed)
        self.api.pointDatesReady.connect(self._on_point_dates_ready)
        self.api.pointDatesFailed.connect(self._on_point_dates_failed)
        self.api.identifyReady.connect(self._on_identify_ready)
        self.api.identifyFailed.connect(self._on_identify_failed)
        self.api.hoverIdentifyReady.connect(self._on_hover_identify_ready)
        self.api.filmstripTileReady.connect(self._on_filmstrip_tile_ready)
        self.api.filmstripTileFailed.connect(self._on_filmstrip_tile_failed)
        self.api.qaGridReady.connect(self._on_qa_grid_ready)
        self.api.qaGridFailed.connect(self._on_qa_grid_failed)
        self.api.metricsReady.connect(self._on_metrics_ready)

        self.state.sourceChanged.connect(self._on_source_or_date_changed)
        self.state.dateChanged.connect(self._on_date_changed)
        self.state.zoomLockChanged.connect(self._on_zoom_lock_changed)
        self.state.renderModeChanged.connect(self._on_render_mode_changed)
        self.state.imagerySettingsChanged.connect(self._on_imagery_settings_changed)

        self.identify_tool.pointClicked.connect(self._on_identify_point_clicked)
        self.identify_tool.pointHovered.connect(self._on_identify_point_hovered)
        self.identify_tool.toolDeactivated.connect(self._on_identify_tool_deactivated)

        if QgsProject is not None:
            QgsProject.instance().readProject.connect(self._on_project_read)

        # Check if a project containing GEHi layers is already open at plugin enable time
        if self.layers.has_gehi_layers_in_project():
            self._on_project_read()

    def unload(self) -> None:
        """Cleanly tears down HUD, dock, map tool, hooks, and child `gehi serve` process."""
        self._metrics_timer.stop()
        if QgsProject is not None:
            try:
                QgsProject.instance().readProject.disconnect(self._on_project_read)
            except Exception:
                pass

        if self.identify_tool is not None:
            canvas = self.iface.mapCanvas()
            if canvas is not None and canvas.mapTool() is self.identify_tool:
                canvas.unsetMapTool(self.identify_tool)
            self.identify_tool.cleanup()
            self.identify_tool = None

        canvas = self.iface.mapCanvas()
        if canvas is not None:
            try:
                canvas.renderComplete.disconnect(self._on_canvas_render_complete_for_timelapse)
            except Exception:
                pass

        if self.swipe_controller is not None:
            self.swipe_controller.cleanup()
            self.swipe_controller = None
        self._swipe_layer_b = None
        self._swipe_spec_b = None

        if self.processing_provider is not None and QgsApplication is not None:
            registry = QgsApplication.processingRegistry()
            if registry is not None:
                try:
                    registry.removeProvider(self.processing_provider)
                except Exception:
                    pass
            self.processing_provider = None

        if is_qt_alive(self._settings_dialog):
            assert self._settings_dialog is not None
            self._settings_dialog.close()
            self._settings_dialog.deleteLater()
        self._settings_dialog = None

        if is_qt_alive(self._export_dialog):
            assert self._export_dialog is not None
            self._export_dialog.close()
            self._export_dialog.deleteLater()
        self._export_dialog = None

        if is_qt_alive(self.hud):
            assert self.hud is not None
            if is_qt_alive(self._dock_host_layout):
                assert self._dock_host_layout is not None
                self._dock_host_layout.removeWidget(self.hud)
            self.hud.cleanup()
            self.hud.hide()
            self.hud.setParent(None)
            self.hud.deleteLater()
        self.hud = None

        if is_qt_alive(self.dock_toolbar):
            assert self.dock_toolbar is not None
            self.iface.mainWindow().removeToolBar(self.dock_toolbar)
            self.dock_toolbar.deleteLater()
        self.dock_toolbar = None
        self._dock_host = None
        self._dock_host_layout = None
        self._dock_widget_action = None

        if self.identify_dock is not None:
            self.iface.removeDockWidget(self.identify_dock)
            self.identify_dock.deleteLater()
            self.identify_dock = None

        if self.layers is not None:
            self.layers.cleanup()
            self.layers = None

        self.api.abort_all()
        self.server.stop()

        for act in (
            self._action_toggle_hud,
            self._action_identify,
            self._action_export,
            self._action_settings,
            self._action_stop_remove,
        ):
            if act is not None:
                self.iface.removePluginWebMenu(self._menu_name, act)
        if self._toolbar is not None:
            self.iface.mainWindow().removeToolBar(self._toolbar)
            self._toolbar.deleteLater()
            self._toolbar = None

    # ------------------------------------------------------------------
    # HUD & Dock creation (lazy)
    # ------------------------------------------------------------------
    def _ensure_hud(self) -> TimelineHud:
        if is_qt_alive(self.hud):
            assert self.hud is not None
            return self.hud
        self.hud = None
        canvas = self.iface.mapCanvas()
        self.hud = TimelineHud(self.state, canvas, parent=canvas.viewport())
        self.hud.identifyToggled.connect(self._sync_identify_from_hud)
        self.hud.swipeToggled.connect(self._on_swipe_toggled)
        self.hud.swipeOrientationRequested.connect(self._on_swipe_toggle_orientation)
        self.hud.swipeBlinkRequested.connect(self._on_swipe_toggle_blink)
        self.hud.swipeSetCompareBRequested.connect(self._on_swipe_set_compare_b)
        self.hud.qaGridToggled.connect(self._on_qa_grid_toggled)
        self.hud.exportRequested.connect(self._open_export_dialog)
        self.hud.settingsRequested.connect(self._open_settings_dialog)
        self.hud.snapshotRequested.connect(self._create_snapshot_layer)
        self.hud.binaryPathRequested.connect(self._choose_binary_path)
        self.hud.stopAndRemoveRequested.connect(self._stop_service_and_remove_layer)
        self.hud.languageModeSelected.connect(self._on_language_mode_selected)
        self.hud.dockModeToggled.connect(self._set_hud_docked)
        self.hud.closeRequested.connect(self._hide_hud_only)
        self.hud.set_qa_grid_active(bool(find_qa_layers()))
        if self.swipe_controller is not None:
            self.hud.set_swipe_checked(self.swipe_controller.is_active())
        return self.hud

    def _ensure_identify_dock(self) -> IdentifyDock:
        if is_qt_alive(self.identify_dock):
            assert self.identify_dock is not None
            return self.identify_dock
        self.identify_dock = IdentifyDock(self.iface.mainWindow())
        self.identify_dock.dateSelected.connect(self._on_filmstrip_date_selected)
        self.identify_dock.previewTileBounds.connect(self._on_identify_preview_bounds)
        self.identify_dock.zoomToTileRequested.connect(self._on_identify_zoom_to_tile)
        self.identify_dock.panToTileRequested.connect(self._on_identify_pan_to_tile)
        self.identify_dock.switchDateAndLockRequested.connect(
            self._on_identify_switch_date_and_lock
        )
        self.iface.addDockWidget(DockWidgetArea.Right, self.identify_dock)
        self.identify_dock.hide()
        return self.identify_dock

    def _ensure_dock_toolbar(self) -> None:
        if is_qt_alive(self.dock_toolbar) and is_qt_alive(self._dock_host):
            return
        self.dock_toolbar = QToolBar(tr("GEHi Historical Imagery"), self.iface.mainWindow())
        self.dock_toolbar.setObjectName("GehiDockedTimelineBar")
        self.dock_toolbar.setMovable(True)
        # Permanent wrapper QWidget inside QToolBar so QWidgetAction NEVER owns self.hud.
        # In Qt C++, ~QWidgetAction() unconditionally deletes its defaultWidget even after
        # reparenting; keeping self._dock_host permanently attached prevents self.hud deletion.
        self._dock_host = QWidget(self.dock_toolbar)
        self._dock_host.setObjectName("GehiDockedTimelineHost")
        self._dock_host.setSizePolicy(make_size_policy(SizePolicy.Expanding, SizePolicy.Preferred))
        self._dock_host_layout = QHBoxLayout(self._dock_host)
        self._dock_host_layout.setContentsMargins(2, 1, 2, 1)
        self._dock_host_layout.setSpacing(0)
        self._dock_widget_action = self.dock_toolbar.addWidget(self._dock_host)
        self.iface.mainWindow().addToolBar(self.dock_toolbar)

    def _attach_hud_to_toolbar(self) -> None:
        if not is_qt_alive(self.hud):
            return
        assert self.hud is not None
        self._ensure_dock_toolbar()
        assert self.dock_toolbar is not None
        assert self._dock_host is not None
        assert self._dock_host_layout is not None
        self.hud.set_docked_visual(True)
        if self.hud.parent() is not self._dock_host:
            self._dock_host_layout.addWidget(self.hud)
        if is_qt_alive(self._dock_widget_action):
            self._dock_widget_action.setVisible(True)
        self.hud.sync_layout_now()
        self._dock_host_layout.activate()
        self._dock_host.updateGeometry()
        self.dock_toolbar.updateGeometry()
        self._dock_host.show()
        self.hud.show()
        self.dock_toolbar.show()

    def _detach_hud_to_canvas(self) -> None:
        if not is_qt_alive(self.hud):
            return
        assert self.hud is not None
        canvas = self.iface.mapCanvas()
        if is_qt_alive(self._dock_host_layout):
            assert self._dock_host_layout is not None
            self._dock_host_layout.removeWidget(self.hud)
        self.hud.setParent(canvas.viewport())
        if is_qt_alive(self.dock_toolbar):
            assert self.dock_toolbar is not None
            self.dock_toolbar.hide()
        self.hud.set_docked_visual(False)
        self.hud.position_floating()
        self.hud.show()

    def _set_hud_docked(self, docked: bool) -> None:
        self._ensure_hud()
        if docked:
            self._attach_hud_to_toolbar()
        else:
            self._detach_hud_to_canvas()

    def _show_hud(self) -> None:
        hud = self._ensure_hud()
        if hud.is_docked:
            self._attach_hud_to_toolbar()
        else:
            if is_qt_alive(self._dock_host_layout):
                assert self._dock_host_layout is not None
                self._dock_host_layout.removeWidget(hud)
            if hud.parent() is not self.iface.mapCanvas().viewport():
                hud.setParent(self.iface.mapCanvas().viewport())
            # Position & size BEFORE first show to prevent cramped first-frame layout flash
            hud.position_floating()
            hud.show()
            hud.position_floating()
        self.state.set_hud_visible(True)
        self._set_hud_action_checked(True)

    def _hide_hud_only(self) -> None:
        """Hides HUD ONLY, keeping the GEHi layer on canvas and `gehi serve` warm."""
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_playing(False)
            self.hud.hide()
        else:
            self.hud = None
        if is_qt_alive(self.dock_toolbar):
            assert self.dock_toolbar is not None
            self.dock_toolbar.hide()
        self.state.set_hud_visible(False)
        self._set_hud_action_checked(False)

    def _set_hud_action_checked(self, checked: bool) -> None:
        if self._action_toggle_hud is not None and self._action_toggle_hud.isChecked() != checked:
            self._action_toggle_hud.blockSignals(True)
            self._action_toggle_hud.setChecked(checked)
            self._action_toggle_hud.blockSignals(False)

    # ------------------------------------------------------------------
    # Toolbar & Menu actions
    # ------------------------------------------------------------------
    def _on_hud_action_toggled(self, checked: bool) -> None:
        if not checked:
            self._hide_hud_only()
            return
        self._pending_show_hud = True
        if self.server.is_running:
            self._show_hud()
            if self.layers is not None:
                self.layers.ensure_active_layer()
            return
        self.state.set_server_state("starting")
        if not self.server.ensure_started():
            self._pending_show_hud = False
            self._set_hud_action_checked(False)

    def _on_identify_action_toggled(self, checked: bool) -> None:
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_identify_checked(checked)
        if not checked:
            canvas = self.iface.mapCanvas()
            if canvas is not None and self.identify_tool is not None and canvas.mapTool() is self.identify_tool:
                canvas.unsetMapTool(self.identify_tool)
            return
        self._pending_activate_identify = True
        if self.server.is_running:
            self._activate_identify_tool()
            return
        self.state.set_server_state("starting")
        if not self.server.ensure_started():
            self._pending_activate_identify = False
            self._set_identify_checked(False)

    def _sync_identify_from_hud(self, checked: bool) -> None:
        if self._action_identify is not None and self._action_identify.isChecked() != checked:
            self._action_identify.setChecked(checked)

    def _set_identify_checked(self, checked: bool) -> None:
        if self._action_identify is not None and self._action_identify.isChecked() != checked:
            self._action_identify.blockSignals(True)
            self._action_identify.setChecked(checked)
            self._action_identify.blockSignals(False)
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_identify_checked(checked)

    def _activate_identify_tool(self) -> None:
        self._pending_activate_identify = False
        if self.identify_tool is None:
            return
        self.iface.mapCanvas().setMapTool(self.identify_tool)
        self._set_identify_checked(True)

    def _on_identify_tool_deactivated(self) -> None:
        self._set_identify_checked(False)

    def _create_snapshot_layer(self) -> None:
        if self.layers is not None and self.server.is_running:
            self.layers.create_snapshot_layer()

    def _choose_binary_path(self) -> None:
        cur = get_configured_binary_path()
        path, _ = QFileDialog.getOpenFileName(
            self.iface.mainWindow(),
            tr("Select gehi executable"),
            cur,
        )
        if not path:
            return
        set_configured_binary_path(path)
        self.state.set_server_state("starting")
        self.server.restart()

    def _stop_service_and_remove_layer(self) -> None:
        self._hide_hud_only()
        if self.swipe_controller is not None:
            self.swipe_controller.stop()
        self._swipe_layer_b = None
        self._swipe_spec_b = None
        remove_qa_layers()
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_qa_grid_active(False)
        if self.identify_tool is not None:
            canvas = self.iface.mapCanvas()
            if canvas is not None and canvas.mapTool() is self.identify_tool:
                canvas.unsetMapTool(self.identify_tool)
            self.identify_tool.clear_highlight()
        if self.identify_dock is not None:
            self.identify_dock.hide()
        if self.layers is not None:
            self.layers.remove_active_layers()
        self._metrics_timer.stop()
        self.api.set_server(None)
        self.server.stop()
        self.state.set_throttle_events(0)

    def _on_language_mode_selected(self, mode: str) -> None:
        locale = set_language_mode(mode)
        self.state.notify_language_changed(locale)
        if self._action_toggle_hud is not None:
            self._action_toggle_hud.setText(tr("GEHi Historical Imagery"))
            self._action_toggle_hud.setToolTip(
                tr("Toggle GEHi Historical Imagery timeline (Ctrl+Alt+G)")
            )
        if self._action_identify is not None:
            self._action_identify.setText(tr("GEHi Tile Identify"))
            self._action_identify.setToolTip(tr("Identify imagery tile metadata on map canvas"))
        if self._action_export is not None:
            self._action_export.setText(tr("Quick export imagery..."))
        if self._action_settings is not None:
            self._action_settings.setText(tr("Settings and diagnostics..."))
        if self._action_stop_remove is not None:
            self._action_stop_remove.setText(tr("Remove GEHi layer and stop service"))
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.retranslate_ui()
        if is_qt_alive(self.identify_dock):
            assert self.identify_dock is not None
            self.identify_dock.retranslate_ui()
        if self.layers is not None:
            self.layers.refresh_layer_titles()

    # ------------------------------------------------------------------
    # Server lifecycle & .qgz project hot-reconnection
    # ------------------------------------------------------------------
    def _on_project_read(self, *_args: Any) -> None:
        if self.layers is None or not self.layers.has_gehi_layers_in_project():
            return
        self._pending_project_reconnect = True
        if self.server.is_running and self.server.server_info is not None:
            self._pending_project_reconnect = False
            self.layers.reconnect_project_layers(self.server.server_info)
            return
        self.state.set_server_state("starting")
        self.server.ensure_started()

    def _on_server_ready(self, info: ServerInfo) -> None:
        self.state.set_server_state("running", info.url, info)
        self.api.set_server(info)
        self._metrics_timer.start()

        if self._pending_project_reconnect and self.layers is not None:
            self._pending_project_reconnect = False
            self.layers.reconnect_project_layers(info)

        if self._pending_show_hud:
            self._pending_show_hud = False
            self._show_hud()
            if self.layers is not None:
                self.layers.ensure_active_layer()

        if self._pending_activate_identify:
            self._activate_identify_tool()

        if self._pending_open_export:
            self._pending_open_export = False
            self._open_export_dialog()

        if is_qt_alive(self._settings_dialog):
            assert self._settings_dialog is not None
            self._settings_dialog.update_server_info(info)

    def _on_server_restarted(self, info: ServerInfo) -> None:
        self.state.set_server_state("running", info.url, info)
        self.api.set_server(info)
        self._metrics_timer.start()
        if self.layers is not None:
            self.layers.reconnect_project_layers(info)
        if self.swipe_controller is not None and self.swipe_controller.is_active() and self._swipe_spec_b is not None:
            self._rebuild_swipe_layer_b(self._swipe_spec_b)
        if is_qt_alive(self._settings_dialog):
            assert self._settings_dialog is not None
            self._settings_dialog.update_server_info(info)

    def _on_server_stopped(self) -> None:
        self._metrics_timer.stop()
        self.api.set_server(None)
        self.state.set_server_state("stopped")
        if is_qt_alive(self._settings_dialog):
            assert self._settings_dialog is not None
            self._settings_dialog.update_server_info(None)

    def _on_server_error(self, message: str) -> None:
        self._metrics_timer.stop()
        self._pending_show_hud = False
        self._pending_activate_identify = False
        self.state.set_server_state("error", message)
        self._push_message(tr("GEHi service failed to start"), message, warning=True)

    def _on_binary_missing(self) -> None:
        self._pending_show_hud = False
        self._pending_activate_identify = False
        self._pending_open_export = False
        self.state.set_server_state("stopped")
        box = QMessageBox(self.iface.mainWindow())
        box.setWindowTitle(tr("gehi binary not found"))
        box.setText(
            tr(
                "Could not locate the gehi CLI binary. "
                "Download it automatically or select an existing executable."
            )
        )
        btn_download = box.addButton(
            tr("Download & Install"),
            QMessageBox.ButtonRole.AcceptRole
            if hasattr(QMessageBox, "ButtonRole")
            else QMessageBox.AcceptRole,
        )
        btn_browse = box.addButton(
            tr("Browse..."),
            QMessageBox.ButtonRole.ActionRole
            if hasattr(QMessageBox, "ButtonRole")
            else QMessageBox.ActionRole,
        )
        box.addButton(
            tr("Cancel"),
            QMessageBox.ButtonRole.RejectRole
            if hasattr(QMessageBox, "ButtonRole")
            else QMessageBox.RejectRole,
        )
        box.exec()
        clicked = box.clickedButton()
        if clicked is btn_download:
            dlg = BinaryDownloadDialog(self.iface.mainWindow())
            dlg.binaryInstalled.connect(self._on_binary_installed)
            dlg.exec()
        elif clicked is btn_browse:
            self._choose_binary_path()

    def _on_binary_installed(self, path: str) -> None:
        if path:
            set_configured_binary_path(path)
            self._pending_show_hud = True
            self.state.set_server_state("starting")
            self.server.restart()

    def _push_message(self, title: str, text: str, *, warning: bool = False) -> None:
        bar = self.iface.messageBar() if self.iface is not None else None
        if bar is None:
            return
        if Qgis is not None:
            level = (
                Qgis.MessageLevel.Warning
                if hasattr(Qgis, "MessageLevel")
                else Qgis.Warning
            ) if warning else (
                Qgis.MessageLevel.Info
                if hasattr(Qgis, "MessageLevel")
                else Qgis.Info
            )
            bar.pushMessage(title, text, level=level, duration=6)
        else:
            bar.pushMessage(title, text, duration=6)

    # ------------------------------------------------------------------
    # State -> Layer synchronization
    # ------------------------------------------------------------------
    def _on_source_or_date_changed(self, _source: str) -> None:
        self.state.set_dates_notice("")
        if self.layers is None or not self.server.is_running:
            return
        self.layers.ensure_active_layer()
        self.layers.trigger_dates_refresh()
        self._refresh_swipe_label_a()

    def _on_date_changed(self, selector: str, display: str) -> None:
        if is_qt_alive(self.identify_dock):
            assert self.identify_dock is not None
            self.identify_dock.highlight_active_date(
                selector, display, self.state.effective_render_source
            )
        if self.layers is None or not self.server.is_running:
            return
        self.layers.ensure_active_layer()
        self._refresh_swipe_label_a()

    def _on_zoom_lock_changed(self, _locked: Any, _suspended: bool, _canvas_z: int) -> None:
        if self.layers is None or not self.server.is_running:
            return
        if self.layers.active_layer() is not None:
            self.layers.ensure_active_layer()

    def _on_render_mode_changed(self, _mode: str) -> None:
        if self.layers is None or not self.server.is_running:
            return
        if self.layers.active_layer() is not None:
            self.layers.ensure_active_layer()

    def _on_imagery_settings_changed(self) -> None:
        if self.layers is None or not self.server.is_running:
            return
        if self.layers.active_layer() is not None:
            self.layers.ensure_active_layer()

    def _on_canvas_render_complete_for_timelapse(self) -> None:
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.notify_frame_rendered()

    # ------------------------------------------------------------------
    # Phase 2B: A/B Swipe, QA Grid Overlay, Settings & Quick Export
    # ------------------------------------------------------------------
    def _spec_badge(self, side: str, spec: LayerSpec) -> str:
        date_lbl = spec.display_date or (tr("Latest") if spec.date == "latest" else spec.date)
        return format_swipe_badge(side, source_display_label(spec.source), date_lbl)

    def _refresh_swipe_label_a(self) -> None:
        if self.swipe_controller is None or not self.swipe_controller.is_active():
            return
        spec_a = self.state.current_layer_spec(is_snapshot=False)
        self.swipe_controller.update_label_a(self._spec_badge("A", spec_a))

    def _rebuild_swipe_layer_b(self, spec_b: LayerSpec) -> bool:
        if self.layers is None or self.swipe_controller is None:
            return False
        layer_b = self.layers.create_comparison_layer(spec_b)
        if layer_b is None:
            return False
        self._swipe_layer_b = layer_b
        self._swipe_spec_b = spec_b
        spec_a = self.state.current_layer_spec(is_snapshot=False)
        label_a = self._spec_badge("A", spec_a)
        label_b = self._spec_badge("B", spec_b)
        if self.swipe_controller.is_active():
            self.swipe_controller.update_layer_b(layer_b, label_b)
            self.swipe_controller.update_label_a(label_a)
        else:
            self.swipe_controller.start(layer_b, label_a, label_b)
        return True

    def _on_swipe_toggled(self, checked: bool) -> None:
        if self.swipe_controller is None:
            return
        if not checked:
            self.swipe_controller.stop()
            self._swipe_layer_b = None
            return
        if not self.server.is_running or self.layers is None:
            if is_qt_alive(self.hud):
                assert self.hud is not None
                self.hud.set_swipe_checked(False)
            return
        spec_b = self._swipe_spec_b or self.state.current_layer_spec(is_snapshot=False)
        if not self._rebuild_swipe_layer_b(spec_b):
            if is_qt_alive(self.hud):
                assert self.hud is not None
                self.hud.set_swipe_checked(False)
            self._push_message(
                tr("A/B swipe comparison"),
                tr("Failed to initialize comparison layer."),
                warning=True,
            )

    def _on_swipe_set_compare_b(self) -> None:
        if not self.server.is_running or self.layers is None:
            return
        spec_b = self.state.current_layer_spec(is_snapshot=False)
        self._rebuild_swipe_layer_b(spec_b)

    def _on_swipe_toggle_orientation(self) -> None:
        if self.swipe_controller is not None and self.swipe_controller.is_active():
            self.swipe_controller.toggle_orientation()

    def _on_swipe_toggle_blink(self) -> None:
        if self.swipe_controller is not None and self.swipe_controller.is_active():
            self.swipe_controller.toggle_blink()

    def _on_swipe_active_changed(self, active: bool) -> None:
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_swipe_checked(active)

    def _on_qa_grid_toggled(self, checked: bool) -> None:
        if not checked:
            remove_qa_layers()
            if is_qt_alive(self.hud):
                assert self.hud is not None
                self.hud.set_qa_grid_active(False)
            return
        if not self.server.is_running or self.layers is None:
            if is_qt_alive(self.hud):
                assert self.hud is not None
                self.hud.set_qa_grid_active(False)
            return
        vp = self.layers.get_canvas_viewport_wgs84()
        if vp is None:
            if is_qt_alive(self.hud):
                assert self.hud is not None
                self.hud.set_qa_grid_active(False)
            return
        bbox, _cx, _cy, zoom = vp
        spec = self.state.current_layer_spec(is_snapshot=False)
        self.api.fetch_qa_grid(
            bbox,
            zoom,
            spec.source,
            spec.date,
            policy=spec.policy,
            fallback=spec.fallback,
            lock_zoom=spec.lock_zoom,
            default_fallback=spec.default_fallback,
            provider_inc=spec.provider_inc,
            provider_exc=spec.provider_exc,
        )

    def _on_qa_grid_ready(self, _gen: int, payload: dict[str, Any]) -> None:
        if QgsProject is None:
            return
        remove_qa_layers()
        layer = build_qa_memory_layer(payload)
        if layer is None:
            if is_qt_alive(self.hud):
                assert self.hud is not None
                self.hud.set_qa_grid_active(False)
            self._push_message(
                tr("Tile QA Grid"),
                tr("No tile QA records returned for current viewport."),
                warning=True,
            )
            return
        QgsProject.instance().addMapLayer(layer, True)
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_qa_grid_active(True)

    def _on_qa_grid_failed(self, _gen: int, error: str) -> None:
        if is_qt_alive(self.hud):
            assert self.hud is not None
            self.hud.set_qa_grid_active(False)
        self._push_message(tr("Tile QA Grid"), error, warning=True)

    def _open_settings_dialog(self) -> None:
        if not is_qt_alive(self._settings_dialog):
            self._settings_dialog = SettingsDialog(
                self.state, self.server.server_info, self.iface.mainWindow()
            )
            self._settings_dialog.imagerySettingsApplied.connect(self._on_settings_imagery_applied)
            self._settings_dialog.configUpdated.connect(self._on_settings_config_updated)
            self._settings_dialog.cacheCleared.connect(self._on_settings_cache_cleared)
            self._settings_dialog.restartServerRequested.connect(self._on_settings_restart_server)
            self._settings_dialog.binaryPathChanged.connect(self._on_settings_binary_changed)
        assert self._settings_dialog is not None
        self._settings_dialog.update_server_info(self.server.server_info)
        self._settings_dialog.show()
        self._settings_dialog.raise_()
        self._settings_dialog.activateWindow()

    def _on_settings_imagery_applied(self, opts: dict[str, Any]) -> None:
        self.state.update_imagery_settings(
            policy=opts.get("policy"),
            fallback=opts.get("fallback"),
            default_fallback=opts.get("default_fallback"),
            provider_inc=opts.get("provider_inc"),
            provider_exc=opts.get("provider_exc"),
            quality=opts.get("quality"),
        )

    def _on_settings_config_updated(self) -> None:
        if self.layers is not None and self.server.is_running:
            self.layers.trigger_dates_refresh()
        self._poll_metrics()

    def _on_settings_cache_cleared(self, _scope: str) -> None:
        canvas = self.iface.mapCanvas()
        if canvas is not None:
            canvas.refresh()

    def _on_settings_restart_server(self) -> None:
        self.state.set_server_state("starting")
        self.server.restart()

    def _on_settings_binary_changed(self, path: str) -> None:
        if path:
            set_configured_binary_path(path)
            if self.server.is_running:
                self.state.set_server_state("starting")
                self.server.restart()

    def _open_export_dialog(self) -> None:
        if not self.server.is_running:
            self._pending_open_export = True
            self.state.set_server_state("starting")
            if not self.server.ensure_started():
                self._pending_open_export = False
            return
        if is_qt_alive(self._export_dialog):
            assert self._export_dialog is not None
            self._export_dialog.close()
            self._export_dialog.deleteLater()
        self._export_dialog = ExportDialog(
            self.iface, self.state, self.server.server_info, self.iface.mainWindow()
        )
        self._export_dialog.exportCompleted.connect(self._on_export_completed)
        self._export_dialog.show()
        self._export_dialog.raise_()
        self._export_dialog.activateWindow()

    def _on_export_completed(self, out_path: str, load_into_qgis: bool) -> None:
        if load_into_qgis and self.layers is not None:
            self.layers.load_exported_output(out_path)
        self._push_message(
            tr("GEHi Quick Export"),
            tr("Export completed: {path}", path=out_path),
            warning=False,
        )

    # ------------------------------------------------------------------
    # API callbacks
    # ------------------------------------------------------------------
    def _on_dates_ready(self, _gen: int, source: str, entries: list[Any]) -> None:
        self.state.set_dates_loading(False)
        if source == self.state.source:
            prev_render_src = self.state.effective_render_source
            self.state.set_dates_notice("")
            self.state.set_dates(entries)
            if (
                source == "all"
                and self.state.effective_render_source != prev_render_src
                and self.layers is not None
                and self.layers.active_layer() is not None
                and self.server.is_running
            ):
                self.layers.ensure_active_layer()

    def _on_dates_budget_exceeded(self, _gen: int, source: str) -> None:
        self.state.set_dates_loading(False)
        if source == self.state.source:
            self.state.set_dates([])
            self.state.set_dates_notice(tr("Zoom in to load historical dates"))

    def _on_dates_failed(self, _gen: int, _err: str) -> None:
        self.state.set_dates_loading(False)
        if self.state.source != "google_default":
            self.state.set_dates_notice(
                tr("Network error: check proxy settings or switch to Esri Wayback")
            )

    def _on_identify_point_clicked(self, lon: float, lat: float, zoom: int) -> None:
        if not self.server.is_running:
            return
        self._last_identify_click = (lon, lat, zoom)
        self._last_identify_result = None
        if self.identify_tool is not None:
            self.identify_tool.show_click_point(lon, lat)
        dock = self._ensure_identify_dock()
        dock.show()
        dock.raise_()
        dock.show_loading()
        dock.show_point_dates_loading()

        spec = self.state.current_layer_spec(is_snapshot=False)
        self.api.fetch_identify(
            lon,
            lat,
            zoom,
            spec.source,
            spec.date,
            policy=spec.policy,
            fallback=spec.fallback,
            lock_zoom=spec.lock_zoom,
            default_fallback=spec.default_fallback,
            provider_inc=spec.provider_inc,
            provider_exc=spec.provider_exc,
            hover=False,
        )
        self.api.fetch_point_dates(
            lon,
            lat,
            self.state.source,
            min_zoom=10,
            max_zoom=20,
            fallback=0,
        )

    def _on_identify_point_hovered(self, lon: float, lat: float, zoom: int) -> None:
        if not self.server.is_running:
            return
        spec = self.state.current_layer_spec(is_snapshot=False)
        self.api.fetch_identify(
            lon,
            lat,
            zoom,
            spec.source,
            spec.date,
            policy=spec.policy,
            fallback=spec.fallback,
            lock_zoom=spec.lock_zoom,
            default_fallback=spec.default_fallback,
            provider_inc=spec.provider_inc,
            provider_exc=spec.provider_exc,
            hover=True,
        )

    def _on_identify_ready(self, _gen: int, result: IdentifyResult) -> None:
        self._last_identify_result = result
        if self.identify_tool is not None:
            self.identify_tool.highlight_tile_bounds(result.tile_bounds if result.found else None)
            self.identify_tool.show_hover_status(result)

        dock = self._ensure_identify_dock()
        dock.set_result(result)
        dock.show()
        dock.raise_()

        # In single-source mode, launch Point Filmstrip immediately.
        # In aggregated (`all`) mode, wait for `_on_point_dates_ready` to populate a merged
        # Google + Esri filmstrip (falling back to single-source if point-dates fails).
        if self.state.source != "all":
            self._launch_single_source_filmstrip(dock, result)

    def _launch_single_source_filmstrip(self, dock: IdentifyDock, result: IdentifyResult) -> None:
        filmstrip_dates = self._collect_filmstrip_dates(result)
        spec = self.state.current_layer_spec(is_snapshot=False)
        gen = self.api.fetch_filmstrip_batch(
            result.lon,
            result.lat,
            result.effective_zoom,
            spec.source,
            [sel for sel, _disp in filmstrip_dates],
            size=160,
            policy=spec.policy,
            fallback=min(4, spec.fallback),
            lock_zoom=spec.lock_zoom,
        )
        dock.prepare_filmstrip(gen, filmstrip_dates, spec.date, spec.source)

    def _launch_dual_source_filmstrip(
        self, dock: IdentifyDock, point_dates: PointDatesResult
    ) -> None:
        if self._last_identify_click is None:
            return
        lon, lat, click_z = self._last_identify_click
        target_z = (
            self._last_identify_result.effective_zoom
            if self._last_identify_result is not None
            else click_z
        )
        # Pick records from the clicked zoom level (or nearest native zoom level with data)
        chosen = None
        for row in point_dates.per_zoom:
            if row.zoom == target_z and row.dated_tiles:
                chosen = row
                break
        if chosen is None:
            candidates = [r for r in point_dates.per_zoom if r.dated_tiles]
            if candidates:
                candidates.sort(key=lambda r: (abs(r.zoom - target_z), -r.zoom))
                chosen = candidates[0]

        items_3: list[tuple[str, str, str]] = []
        if chosen is not None:
            seen: set[tuple[str, str]] = set()
            for rec in chosen.dated_tiles:
                src = rec.effective_source
                key = (src, rec.selector)
                if key not in seen:
                    seen.add(key)
                    items_3.append((rec.selector, rec.date, src))

        spec = self.state.current_layer_spec(is_snapshot=False)
        gen = self.api.fetch_filmstrip_batch(
            lon,
            lat,
            chosen.zoom if chosen is not None else target_z,
            spec.source,
            [(sel, src) for sel, _disp, src in items_3],
            size=160,
            policy=spec.policy,
            fallback=min(4, spec.fallback),
            lock_zoom=spec.lock_zoom,
        )
        dock.prepare_filmstrip(gen, items_3, spec.date, spec.source)

    def _collect_filmstrip_dates(self, result: IdentifyResult) -> list[tuple[str, str]]:
        # For Wayback, map dates to r<release_num> selectors when present in viewport timeline
        if result.source == "wayback":
            by_date = {e.display_date: e.selector for e in self.state.dates}
            if result.available_dates:
                return [(by_date.get(d, d), d) for d in result.available_dates]
            return [(e.selector, e.display_date) for e in self.state.dates]
        return [(d, d) for d in result.available_dates]

    def _on_identify_failed(self, _gen: int, error: str) -> None:
        if self.identify_dock is not None:
            self.identify_dock.show_error(error)

    def _on_hover_identify_ready(self, _gen: int, result: IdentifyResult) -> None:
        if self.identify_tool is not None:
            self.identify_tool.show_hover_status(result)

    def _on_filmstrip_tile_ready(self, gen: int, date_selector: str, data: bytes) -> None:
        if self.identify_dock is not None:
            self.identify_dock.update_filmstrip_tile(gen, date_selector, data)

    def _on_filmstrip_tile_failed(self, gen: int, date_selector: str) -> None:
        if self.identify_dock is not None:
            self.identify_dock.mark_filmstrip_failed(gen, date_selector)

    def _on_filmstrip_date_selected(
        self, date_selector: str, display_date: str, item_source: str = ""
    ) -> None:
        self.state.set_date(date_selector, display_date, item_source=item_source)
        if self.layers is not None and self.server.is_running:
            self.layers.ensure_active_layer()

    def _on_point_dates_ready(self, _gen: int, result: PointDatesResult) -> None:
        if is_qt_alive(self.identify_dock):
            assert self.identify_dock is not None
            self.identify_dock.set_point_dates(result)
            if result.source == "all":
                self._launch_dual_source_filmstrip(self.identify_dock, result)

    def _on_point_dates_failed(self, _gen: int, error: str) -> None:
        if is_qt_alive(self.identify_dock):
            assert self.identify_dock is not None
            self.identify_dock.show_point_dates_error(error)
            if self.state.source == "all" and self._last_identify_result is not None:
                self._launch_single_source_filmstrip(self.identify_dock, self._last_identify_result)

    def _on_identify_preview_bounds(self, bounds: Any) -> None:
        if self.identify_tool is not None and isinstance(bounds, tuple) and len(bounds) == 4:
            self.identify_tool.highlight_tile_bounds(bounds)

    def _on_identify_zoom_to_tile(
        self, bounds: Any, date_selector: str, display_date: str, item_source: str = ""
    ) -> None:
        if self.layers is not None and isinstance(bounds, tuple) and len(bounds) == 4:
            self.layers.zoom_to_tile_bounds(bounds)
        if self.identify_tool is not None and isinstance(bounds, tuple) and len(bounds) == 4:
            self.identify_tool.highlight_tile_bounds(bounds)
        if date_selector:
            self.state.set_date(date_selector, display_date, item_source=item_source)
            if self.layers is not None and self.server.is_running:
                self.layers.ensure_active_layer()

    def _on_identify_pan_to_tile(self, bounds: Any) -> None:
        if self.layers is not None and isinstance(bounds, tuple) and len(bounds) == 4:
            self.layers.pan_to_tile_bounds(bounds)
        if self.identify_tool is not None and isinstance(bounds, tuple) and len(bounds) == 4:
            self.identify_tool.highlight_tile_bounds(bounds)

    def _on_identify_switch_date_and_lock(
        self,
        date_selector: str,
        display_date: str,
        target_zoom: int,
        bounds: Any,
        item_source: str = "",
    ) -> None:
        bounds_tuple = bounds if isinstance(bounds, tuple) and len(bounds) == 4 else None
        if self.layers is not None:
            self.layers.switch_date_and_lock_zoom(
                date_selector,
                display_date,
                target_zoom,
                bounds_tuple,
                item_source=item_source,
            )
        else:
            self.state.set_locked_zoom(target_zoom)
            if date_selector:
                self.state.set_date(date_selector, display_date, item_source=item_source)
        if self.identify_tool is not None and bounds_tuple is not None:
            self.identify_tool.highlight_tile_bounds(bounds_tuple)

    def _poll_metrics(self) -> None:
        if self.server.is_running:
            self.api.fetch_metrics()

    def _on_metrics_ready(self, payload: dict[str, Any]) -> None:
        egresses = payload.get("engine", {}).get("egress", [])
        total_throttles = 0
        if isinstance(egresses, list):
            for eg in egresses:
                if isinstance(eg, dict):
                    total_throttles += int(eg.get("throttle_events", 0) or 0)
        self.state.set_throttle_events(total_throttles)
