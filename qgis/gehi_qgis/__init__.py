"""GEHi Historical Imagery QGIS plugin entry point."""

from __future__ import annotations

from typing import Any


def classFactory(iface: Any) -> Any:  # noqa: N802
    """QGIS plugin loader factory."""
    from .plugin import GehiPlugin

    return GehiPlugin(iface)
