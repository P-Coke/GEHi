"""Lightweight zero-compile internationalization for GEHi QGIS plugin.

English source strings act as built-in fallback keys; `i18n/zh_CN.json` provides
Simplified Chinese translations aligned with official QGIS terminology.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from qgis.PyQt.QtCore import QSettings

_I18N_DIR = Path(__file__).resolve().parent / "i18n"
_SETTINGS_KEY = "gehi/language"
_VALID_MODES = ("auto", "zh_CN", "en")

_CATALOG_CACHE: dict[str, dict[str, str]] = {}
_ACTIVE_LOCALE: str = "en"


def _load_catalog(locale: str) -> dict[str, str]:
    if locale in _CATALOG_CACHE:
        return _CATALOG_CACHE[locale]
    path = _I18N_DIR / f"{locale}.json"
    if not path.is_file():
        _CATALOG_CACHE[locale] = {}
        return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(data, dict):
            catalog = {str(k): str(v) for k, v in data.items()}
            _CATALOG_CACHE[locale] = catalog
            return catalog
    except Exception:
        pass
    _CATALOG_CACHE[locale] = {}
    return {}


def detect_qgis_locale() -> str:
    """Detects QGIS UI locale from QSettings and maps zh_* to zh_CN, else en."""
    raw = str(QSettings().value("locale/userLocale", "en") or "en").strip()
    if raw.lower().startswith("zh"):
        return "zh_CN"
    return "en"


def get_language_mode() -> str:
    """Returns persisted language preference: 'auto', 'zh_CN', or 'en'."""
    mode = str(QSettings().value(_SETTINGS_KEY, "auto") or "auto").strip()
    return mode if mode in _VALID_MODES else "auto"


def resolve_locale(mode: str | None = None) -> str:
    eff_mode = get_language_mode() if mode is None else mode
    if eff_mode == "zh_CN":
        return "zh_CN"
    if eff_mode == "en":
        return "en"
    return detect_qgis_locale()


def set_language_mode(mode: str) -> str:
    """Persists language mode and activates the resolved locale immediately."""
    eff_mode = mode if mode in _VALID_MODES else "auto"
    QSettings().setValue(_SETTINGS_KEY, eff_mode)
    return refresh_locale(eff_mode)


def refresh_locale(mode: str | None = None) -> str:
    """Re-evaluates and caches the active locale."""
    global _ACTIVE_LOCALE
    _ACTIVE_LOCALE = resolve_locale(mode)
    if _ACTIVE_LOCALE != "en":
        _load_catalog(_ACTIVE_LOCALE)
    return _ACTIVE_LOCALE


def active_locale() -> str:
    return _ACTIVE_LOCALE


def tr(text: str, **kwargs: Any) -> str:
    """Translates English source `text` into the active locale and formats placeholders."""
    template = text
    if _ACTIVE_LOCALE != "en":
        catalog = _load_catalog(_ACTIVE_LOCALE)
        template = catalog.get(text, text)
    if kwargs:
        try:
            return template.format(**kwargs)
        except Exception:
            return template
    return template


# Initialize active locale on module import
refresh_locale()
