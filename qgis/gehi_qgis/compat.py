"""Qt5 / Qt6 compatibility layer, native theme palette derivation, and icon helpers.

All Qt enum lookups are centralized here so the rest of the plugin never touches
PyQt5-only bare enum attributes and runs cleanly across QGIS 3.40 (Qt5) and QGIS 4.0+ (Qt6).
"""

from __future__ import annotations

from collections.abc import Sequence
from pathlib import Path
from typing import Any

from qgis.PyQt import QtCore, QtGui, QtNetwork, QtWidgets

try:
    from qgis.PyQt import sip as _qt_sip
except Exception:  # pragma: no cover
    _qt_sip = None  # type: ignore[assignment]

try:
    from qgis.core import QgsApplication
except Exception:  # pragma: no cover - allows standalone Qt unit testing outside QGIS
    QgsApplication = None  # type: ignore[assignment]

IS_QT6: bool = QtCore.QT_VERSION_STR.startswith("6.")

# QAction moved from QtWidgets (Qt5) to QtGui (Qt6)
QAction = QtGui.QAction if hasattr(QtGui, "QAction") else QtWidgets.QAction

_PLUGIN_ROOT = Path(__file__).resolve().parent
_ICONS_DIR = _PLUGIN_ROOT / "resources" / "icons"


def _scoped(owner: Any, scope_name: str, member: str) -> Any:
    scope = getattr(owner, scope_name, None)
    if scope is not None and hasattr(scope, member):
        return getattr(scope, member)
    return getattr(owner, member)


def is_qt_alive(obj: Any) -> bool:
    """Returns True iff `obj` is a non-None Qt wrapper whose underlying C++ object is still alive."""
    if obj is None:
        return False
    if _qt_sip is not None:
        try:
            return not bool(_qt_sip.isdeleted(obj))
        except Exception:
            pass
    try:
        obj.objectName()
        return True
    except RuntimeError:
        return False


class Align:
    Left = _scoped(QtCore.Qt, "AlignmentFlag", "AlignLeft")
    Right = _scoped(QtCore.Qt, "AlignmentFlag", "AlignRight")
    HCenter = _scoped(QtCore.Qt, "AlignmentFlag", "AlignHCenter")
    VCenter = _scoped(QtCore.Qt, "AlignmentFlag", "AlignVCenter")
    Center = _scoped(QtCore.Qt, "AlignmentFlag", "AlignCenter")
    Top = _scoped(QtCore.Qt, "AlignmentFlag", "AlignTop")
    Bottom = _scoped(QtCore.Qt, "AlignmentFlag", "AlignBottom")


class Orientation:
    Horizontal = _scoped(QtCore.Qt, "Orientation", "Horizontal")
    Vertical = _scoped(QtCore.Qt, "Orientation", "Vertical")


class CursorShape:
    Arrow = _scoped(QtCore.Qt, "CursorShape", "ArrowCursor")
    Cross = _scoped(QtCore.Qt, "CursorShape", "CrossCursor")
    PointingHand = _scoped(QtCore.Qt, "CursorShape", "PointingHandCursor")
    OpenHand = _scoped(QtCore.Qt, "CursorShape", "OpenHandCursor")
    ClosedHand = _scoped(QtCore.Qt, "CursorShape", "ClosedHandCursor")
    SizeHor = _scoped(QtCore.Qt, "CursorShape", "SizeHorCursor")


class FocusPolicy:
    NoFocus = _scoped(QtCore.Qt, "FocusPolicy", "NoFocus")
    StrongFocus = _scoped(QtCore.Qt, "FocusPolicy", "StrongFocus")
    ClickFocus = _scoped(QtCore.Qt, "FocusPolicy", "ClickFocus")


class MouseButton:
    LeftButton = _scoped(QtCore.Qt, "MouseButton", "LeftButton")
    RightButton = _scoped(QtCore.Qt, "MouseButton", "RightButton")
    NoButton = _scoped(QtCore.Qt, "MouseButton", "NoButton")


class Key:
    Left = _scoped(QtCore.Qt, "Key", "Key_Left")
    Right = _scoped(QtCore.Qt, "Key", "Key_Right")
    Home = _scoped(QtCore.Qt, "Key", "Key_Home")
    End = _scoped(QtCore.Qt, "Key", "Key_End")
    Escape = _scoped(QtCore.Qt, "Key", "Key_Escape")


class KeyboardModifier:
    NoModifier = _scoped(QtCore.Qt, "KeyboardModifier", "NoModifier")
    AltModifier = _scoped(QtCore.Qt, "KeyboardModifier", "AltModifier")
    ControlModifier = _scoped(QtCore.Qt, "KeyboardModifier", "ControlModifier")
    ShiftModifier = _scoped(QtCore.Qt, "KeyboardModifier", "ShiftModifier")


class PenStyle:
    SolidLine = _scoped(QtCore.Qt, "PenStyle", "SolidLine")
    NoPen = _scoped(QtCore.Qt, "PenStyle", "NoPen")


class BrushStyle:
    SolidPattern = _scoped(QtCore.Qt, "BrushStyle", "SolidPattern")
    NoBrush = _scoped(QtCore.Qt, "BrushStyle", "NoBrush")


class ItemDataRole:
    UserRole = _scoped(QtCore.Qt, "ItemDataRole", "UserRole")
    DisplayRole = _scoped(QtCore.Qt, "ItemDataRole", "DisplayRole")


class DockWidgetArea:
    Left = _scoped(QtCore.Qt, "DockWidgetArea", "LeftDockWidgetArea")
    Right = _scoped(QtCore.Qt, "DockWidgetArea", "RightDockWidgetArea")
    Top = _scoped(QtCore.Qt, "DockWidgetArea", "TopDockWidgetArea")
    Bottom = _scoped(QtCore.Qt, "DockWidgetArea", "BottomDockWidgetArea")


class WidgetAttribute:
    StyledBackground = _scoped(QtCore.Qt, "WidgetAttribute", "WA_StyledBackground")
    Hover = _scoped(QtCore.Qt, "WidgetAttribute", "WA_Hover")
    TranslucentBackground = _scoped(QtCore.Qt, "WidgetAttribute", "WA_TranslucentBackground")


class ToolButtonStyle:
    IconOnly = _scoped(QtCore.Qt, "ToolButtonStyle", "ToolButtonIconOnly")
    TextOnly = _scoped(QtCore.Qt, "ToolButtonStyle", "ToolButtonTextOnly")
    TextBesideIcon = _scoped(QtCore.Qt, "ToolButtonStyle", "ToolButtonTextBesideIcon")


class ToolButtonPopupMode:
    InstantPopup = _scoped(QtWidgets.QToolButton, "ToolButtonPopupMode", "InstantPopup")
    MenuButtonPopup = _scoped(QtWidgets.QToolButton, "ToolButtonPopupMode", "MenuButtonPopup")


class ArrowType:
    NoArrow = _scoped(QtCore.Qt, "ArrowType", "NoArrow")
    RightArrow = _scoped(QtCore.Qt, "ArrowType", "RightArrow")
    DownArrow = _scoped(QtCore.Qt, "ArrowType", "DownArrow")


class ContextMenuPolicy:
    CustomContextMenu = _scoped(QtCore.Qt, "ContextMenuPolicy", "CustomContextMenu")


class SizePolicy:
    Fixed = _scoped(QtWidgets.QSizePolicy, "Policy", "Fixed")
    Preferred = _scoped(QtWidgets.QSizePolicy, "Policy", "Preferred")
    Expanding = _scoped(QtWidgets.QSizePolicy, "Policy", "Expanding")
    Minimum = _scoped(QtWidgets.QSizePolicy, "Policy", "Minimum")
    MinimumExpanding = _scoped(QtWidgets.QSizePolicy, "Policy", "MinimumExpanding")
    Maximum = _scoped(QtWidgets.QSizePolicy, "Policy", "Maximum")


class ScrollBarPolicy:
    AsNeeded = _scoped(QtCore.Qt, "ScrollBarPolicy", "ScrollBarAsNeeded")
    AlwaysOff = _scoped(QtCore.Qt, "ScrollBarPolicy", "ScrollBarAlwaysOff")
    AlwaysOn = _scoped(QtCore.Qt, "ScrollBarPolicy", "ScrollBarAlwaysOn")


class FrameShape:
    NoFrame = _scoped(QtWidgets.QFrame, "Shape", "NoFrame")
    StyledPanel = _scoped(QtWidgets.QFrame, "Shape", "StyledPanel")
    HLine = _scoped(QtWidgets.QFrame, "Shape", "HLine")
    VLine = _scoped(QtWidgets.QFrame, "Shape", "VLine")


class RenderHint:
    Antialiasing = _scoped(QtGui.QPainter, "RenderHint", "Antialiasing")
    SmoothPixmapTransform = _scoped(QtGui.QPainter, "RenderHint", "SmoothPixmapTransform")


class EventType:
    Resize = _scoped(QtCore.QEvent, "Type", "Resize")
    Enter = _scoped(QtCore.QEvent, "Type", "Enter")
    Leave = _scoped(QtCore.QEvent, "Type", "Leave")
    PaletteChange = _scoped(QtCore.QEvent, "Type", "PaletteChange")
    ApplicationPaletteChange = _scoped(QtCore.QEvent, "Type", "ApplicationPaletteChange")
    FontChange = _scoped(QtCore.QEvent, "Type", "FontChange")
    Show = _scoped(QtCore.QEvent, "Type", "Show")
    DeferredDelete = _scoped(QtCore.QEvent, "Type", "DeferredDelete")


class PaletteRole:
    Window = _scoped(QtGui.QPalette, "ColorRole", "Window")
    WindowText = _scoped(QtGui.QPalette, "ColorRole", "WindowText")
    Base = _scoped(QtGui.QPalette, "ColorRole", "Base")
    AlternateBase = _scoped(QtGui.QPalette, "ColorRole", "AlternateBase")
    Text = _scoped(QtGui.QPalette, "ColorRole", "Text")
    Button = _scoped(QtGui.QPalette, "ColorRole", "Button")
    ButtonText = _scoped(QtGui.QPalette, "ColorRole", "ButtonText")
    Mid = _scoped(QtGui.QPalette, "ColorRole", "Mid")
    Dark = _scoped(QtGui.QPalette, "ColorRole", "Dark")
    Light = _scoped(QtGui.QPalette, "ColorRole", "Light")
    Highlight = _scoped(QtGui.QPalette, "ColorRole", "Highlight")
    HighlightedText = _scoped(QtGui.QPalette, "ColorRole", "HighlightedText")


class NetworkError:
    NoError = _scoped(QtNetwork.QNetworkReply, "NetworkError", "NoError")
    OperationCanceledError = _scoped(QtNetwork.QNetworkReply, "NetworkError", "OperationCanceledError")


class NetworkAttribute:
    HttpStatusCode = _scoped(QtNetwork.QNetworkRequest, "Attribute", "HttpStatusCodeAttribute")


class KnownHeaders:
    ContentTypeHeader = _scoped(QtNetwork.QNetworkRequest, "KnownHeaders", "ContentTypeHeader")


class ProcessState:
    NotRunning = _scoped(QtCore.QProcess, "ProcessState", "NotRunning")
    Starting = _scoped(QtCore.QProcess, "ProcessState", "Starting")
    Running = _scoped(QtCore.QProcess, "ProcessState", "Running")


class ProcessChannelMode:
    SeparateChannels = _scoped(QtCore.QProcess, "ProcessChannelMode", "SeparateChannels")


class TextInteractionFlag:
    TextSelectableByMouse = _scoped(QtCore.Qt, "TextInteractionFlag", "TextSelectableByMouse")


class SystemFont:
    FixedFont = _scoped(QtGui.QFontDatabase, "SystemFont", "FixedFont")


class AspectRatioMode:
    KeepAspectRatio = _scoped(QtCore.Qt, "AspectRatioMode", "KeepAspectRatio")


class TransformationMode:
    SmoothTransformation = _scoped(QtCore.Qt, "TransformationMode", "SmoothTransformation")


class ComboSizeAdjustPolicy:
    AdjustToContents = _scoped(
        QtWidgets.QComboBox, "SizeAdjustPolicy", "AdjustToContents"
    )


class SelectionMode:
    SingleSelection = _scoped(
        QtWidgets.QAbstractItemView, "SelectionMode", "SingleSelection"
    )


class SelectionBehavior:
    SelectRows = _scoped(
        QtWidgets.QAbstractItemView, "SelectionBehavior", "SelectRows"
    )


class EditTrigger:
    NoEditTriggers = _scoped(
        QtWidgets.QAbstractItemView, "EditTrigger", "NoEditTriggers"
    )


class HeaderResizeMode:
    ResizeToContents = _scoped(
        QtWidgets.QHeaderView, "ResizeMode", "ResizeToContents"
    )
    Stretch = _scoped(QtWidgets.QHeaderView, "ResizeMode", "Stretch")
    Interactive = _scoped(QtWidgets.QHeaderView, "ResizeMode", "Interactive")


class EasingCurveType:
    OutCubic = _scoped(QtCore.QEasingCurve, "Type", "OutCubic")


def event_pos(event: Any) -> QtCore.QPoint:
    """Returns mouse event position as QPoint in both Qt5 and Qt6."""
    if hasattr(event, "position"):
        return event.position().toPoint()
    return event.pos()


def event_global_pos(event: Any) -> QtCore.QPoint:
    """Returns mouse event global position as QPoint in both Qt5 and Qt6."""
    if hasattr(event, "globalPosition"):
        return event.globalPosition().toPoint()
    return event.globalPos()


def make_size_policy(horizontal: Any, vertical: Any) -> QtWidgets.QSizePolicy:
    return QtWidgets.QSizePolicy(horizontal, vertical)


def monospace_font(reference: QtGui.QFont | None = None, point_delta: int = 0) -> QtGui.QFont:
    """Returns the OS fixed-width font sized proportionally to the active Qt UI font."""
    font = QtGui.QFontDatabase.systemFont(SystemFont.FixedFont)
    if reference is not None and reference.pointSize() > 0:
        font.setPointSize(max(7, reference.pointSize() + point_delta))
    return font


def is_dark_palette(palette: QtGui.QPalette) -> bool:
    """Detects dark QGIS themes dynamically via QPalette window luminance."""
    win = palette.color(PaletteRole.Window)
    lum = 0.299 * win.red() + 0.587 * win.green() + 0.114 * win.blue()
    return lum < 128.0


def rgba_css(color: QtGui.QColor, alpha: int | None = None) -> str:
    a = color.alpha() if alpha is None else max(0, min(255, alpha))
    return f"rgba({color.red()}, {color.green()}, {color.blue()}, {a})"


def derive_hud_colors(palette: QtGui.QPalette) -> dict[str, QtGui.QColor]:
    """Derives all HUD / dock surface, border, tick, and badge colors from the active QPalette."""
    dark = is_dark_palette(palette)
    win = QtGui.QColor(palette.color(PaletteRole.Window))
    text = QtGui.QColor(palette.color(PaletteRole.WindowText))
    mid = QtGui.QColor(palette.color(PaletteRole.Mid))
    highlight = QtGui.QColor(palette.color(PaletteRole.Highlight))
    highlighted_text = QtGui.QColor(palette.color(PaletteRole.HighlightedText))
    base = QtGui.QColor(palette.color(PaletteRole.Base))

    surface = QtGui.QColor(win)
    surface.setAlpha(232 if dark else 238)

    border = QtGui.QColor(mid)
    border.setAlpha(180 if dark else 155)

    muted_text = QtGui.QColor(text)
    muted_text.setAlpha(160)

    track = QtGui.QColor(text)
    track.setAlpha(58 if dark else 52)

    tick_minor = QtGui.QColor(text)
    tick_minor.setAlpha(110 if dark else 95)

    tick_major = QtGui.QColor(highlight)
    tick_major.setAlpha(230)

    hover_bg = QtGui.QColor(text)
    hover_bg.setAlpha(26 if dark else 20)

    pill_bg = QtGui.QColor(base)
    pill_bg.setAlpha(210 if dark else 225)

    # Muted QGIS-aligned semantic dot/accent tones (softened for both light and dark palettes)
    status_ok = QtGui.QColor("#7ab55c" if dark else "#5d9641")
    status_warn = QtGui.QColor("#e6b84d" if dark else "#c48f1d")
    status_info = QtGui.QColor("#6e97c4" if dark else "#4c78a8")
    status_muted = QtGui.QColor(muted_text)

    return {
        "surface": surface,
        "border": border,
        "text": text,
        "muted_text": muted_text,
        "track": track,
        "tick_minor": tick_minor,
        "tick_major": tick_major,
        "highlight": highlight,
        "highlighted_text": highlighted_text,
        "hover_bg": hover_bg,
        "pill_bg": pill_bg,
        "status_ok": status_ok,
        "status_warn": status_warn,
        "status_info": status_info,
        "status_muted": status_muted,
    }


def load_icon(
    bundled_svg: str | None = None,
    theme_names: Sequence[str] = (),
) -> QtGui.QIcon:
    """Loads a QGIS native theme icon first, falling back to our bundled 24x24 flat SVG."""
    if QgsApplication is not None:
        for theme_name in theme_names:
            icon = QgsApplication.getThemeIcon(theme_name)
            if icon is not None and not icon.isNull():
                return icon
    if bundled_svg:
        svg_path = _ICONS_DIR / bundled_svg
        if svg_path.is_file():
            return QtGui.QIcon(str(svg_path))
    return QtGui.QIcon()


def exec_dialog(dialog: QtWidgets.QDialog) -> int:
    if hasattr(dialog, "exec"):
        return int(dialog.exec())
    return int(dialog.exec_())


def configure_loopback_nam(nam: Any) -> Any:
    """Forces direct loopback (`NoProxy`) on a `QNetworkAccessManager` talking to local `gehi serve`.

    Prevents Windows/macOS system or broken VPN proxies from intercepting `127.0.0.1` calls.
    """
    try:
        no_proxy_type = _scoped(QtNetwork.QNetworkProxy, "ProxyType", "NoProxy")
        nam.setProxy(QtNetwork.QNetworkProxy(no_proxy_type))
    except Exception:
        pass
    return nam


def exec_menu(menu: QtWidgets.QMenu, pos: QtCore.QPoint) -> Any:
    if hasattr(menu, "exec"):
        return menu.exec(pos)
    return menu.exec_(pos)
