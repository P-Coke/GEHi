"""QGIS Processing Toolbox provider registering all GEHi historical imagery algorithms."""

from __future__ import annotations

from collections.abc import Callable

from qgis.core import QgsProcessingProvider
from qgis.PyQt import QtGui

from ..compat import load_icon
from ..core.state import ServerInfo
from ..i18n import tr
from .algorithms import (
    GehiBatchAlgorithm,
    GehiCatalogAlgorithm,
    GehiDownloadAlgorithm,
    GehiQaGridAlgorithm,
)


class GehiProcessingProvider(QgsProcessingProvider):
    """Exposes GEHi download, catalog, batch, and tile QA grid algorithms in QGIS Processing."""

    def __init__(self, server_getter: Callable[[], ServerInfo | None]) -> None:
        super().__init__()
        self._server_getter = server_getter

    def id(self) -> str:
        return "gehi"

    def name(self) -> str:
        return tr("GEHi Historical Imagery")

    def longName(self) -> str:  # noqa: N802
        return tr("GEHi Historical Imagery")

    def icon(self) -> QtGui.QIcon:
        return load_icon("gehi_main.svg")

    def loadAlgorithms(self) -> None:  # noqa: N802
        self.addAlgorithm(GehiDownloadAlgorithm(self._server_getter))
        self.addAlgorithm(GehiCatalogAlgorithm(self._server_getter))
        self.addAlgorithm(GehiBatchAlgorithm(self._server_getter))
        self.addAlgorithm(GehiQaGridAlgorithm(self._server_getter))
