"""Single source of truth for GEHi QGIS plugin state and pure geospatial zoom helpers."""

from __future__ import annotations

import json
import math
from dataclasses import dataclass, field
from typing import Any

from qgis.PyQt.QtCore import QObject, QSettings, pyqtSignal

# Standard Web Mercator (EPSG:3857) ground resolution at zoom 0 for 256px tiles (m/px)
WEBMERCATOR_RES_Z0_256: float = 156543.03392804097
MAX_ZOOM_LEVEL: int = 21
# Matches gehi-core's hard single-tile ceiling `view_z + 2`
ZOOM_LOCK_MAX_DELTA: int = 2

VALID_SOURCES: tuple[str, ...] = ("google", "google_default", "wayback", "all")
CONCRETE_SOURCES: tuple[str, ...] = ("google", "google_default", "wayback")
VALID_RENDER_MODES: tuple[str, ...] = ("wmts512", "xyz256")


@dataclass(frozen=True)
class ServerInfo:
    """Parsed JSON readiness handshake from `gehi serve`."""

    url: str
    host: str
    port: int
    token: str | None
    api_version: int
    gehi_version: str
    pid: int


@dataclass(frozen=True)
class DateEntry:
    """Single historical imagery date available in the active viewport."""

    date: str
    source: str
    coverage_ratio: float = 1.0
    tile_count: int | None = None
    release_num: int | None = None
    item_title: str | None = None

    @property
    def selector(self) -> str:
        """Date/release path token accepted by /tiles and /wmts endpoints."""
        if self.source == "wayback" and self.release_num is not None:
            return f"r{self.release_num}"
        return self.date

    @property
    def display_date(self) -> str:
        return self.date

    @property
    def coverage_pct(self) -> int:
        return max(0, min(100, int(round(self.coverage_ratio * 100.0))))

    @property
    def is_major(self) -> bool:
        return self.coverage_ratio >= 0.70

    @classmethod
    def from_timeline_dict(cls, item: dict[str, Any]) -> DateEntry:
        return cls(
            date=str(item.get("date", "")),
            source=str(item.get("source", "google")),
            coverage_ratio=float(item.get("coverage_ratio", 1.0)),
            tile_count=int(item["tile_count"]) if item.get("tile_count") is not None else None,
            release_num=int(item["release_num"]) if item.get("release_num") is not None else None,
            item_title=str(item["item_title"]) if item.get("item_title") is not None else None,
        )


@dataclass(frozen=True)
class LayerSpec:
    """Serializable specification persisted inside QGIS layer customProperty('gehi/spec')."""

    source: str = "google"
    date: str = "latest"
    render_mode: str = "wmts512"
    policy: str = "on_or_before"
    fallback: int = 6
    lock_zoom: int | None = None
    zoom_offset: int = 0
    default_fallback: bool = True
    quality: int = 88
    provider_inc: str = ""
    provider_exc: str = ""
    is_snapshot: bool = False
    display_date: str = ""

    def to_json(self) -> str:
        return json.dumps(
            {
                "version": 1,
                "source": self.source,
                "date": self.date,
                "render_mode": self.render_mode,
                "policy": self.policy,
                "fallback": self.fallback,
                "lock_zoom": self.lock_zoom,
                "zoom_offset": self.zoom_offset,
                "default_fallback": self.default_fallback,
                "quality": self.quality,
                "provider_inc": self.provider_inc,
                "provider_exc": self.provider_exc,
                "is_snapshot": self.is_snapshot,
                "display_date": self.display_date,
            },
            separators=(",", ":"),
        )

    @classmethod
    def from_json(cls, raw: str) -> LayerSpec | None:
        if not raw or not isinstance(raw, str):
            return None
        try:
            data = json.loads(raw)
        except Exception:
            return None
        if not isinstance(data, dict):
            return None
        source = str(data.get("source", "google"))
        if source not in CONCRETE_SOURCES:
            source = "google"
        render_mode = str(data.get("render_mode", "wmts512"))
        if render_mode not in VALID_RENDER_MODES:
            render_mode = "wmts512"
        lock_raw = data.get("lock_zoom")
        lock_zoom = int(lock_raw) if isinstance(lock_raw, int) and 0 <= lock_raw <= MAX_ZOOM_LEVEL else None
        return cls(
            source=source,
            date=str(data.get("date", "latest")) or "latest",
            render_mode=render_mode,
            policy=str(data.get("policy", "on_or_before")) or "on_or_before",
            fallback=max(0, min(8, int(data.get("fallback", 6)))),
            lock_zoom=lock_zoom,
            zoom_offset=max(-4, min(2, int(data.get("zoom_offset", 0)))),
            default_fallback=bool(data.get("default_fallback", True)),
            quality=max(40, min(100, int(data.get("quality", 88)))),
            provider_inc=str(data.get("provider_inc", "") or ""),
            provider_exc=str(data.get("provider_exc", "") or ""),
            is_snapshot=bool(data.get("is_snapshot", False)),
            display_date=str(data.get("display_date", "")),
        )


@dataclass
class IdentifyResult:
    """Parsed response from `GET /api/identify`."""

    source: str
    lon: float
    lat: float
    requested_zoom: int
    effective_zoom: int
    target_date: str | None
    match_policy: str
    found: bool
    target_tile_id: str
    got_tile_id: str | None
    got_level: int | None
    is_fallback_zoom: bool
    fallback_depth: int
    is_default_layer: bool
    actual_date: str | None
    date_diff_days: int | None
    epoch: int | None
    provider_id: int | None
    copyright: str | None
    release_num: int | None
    item_title: str | None
    tile_bounds: tuple[float, float, float, float] | None
    available_dates: list[str] = field(default_factory=list)

    @classmethod
    def from_api_dict(cls, data: dict[str, Any]) -> IdentifyResult:
        tb = data.get("tile_bounds")
        bounds_tuple: tuple[float, float, float, float] | None = None
        if isinstance(tb, dict) and all(k in tb for k in ("west", "south", "east", "north")):
            bounds_tuple = (
                float(tb["west"]),
                float(tb["south"]),
                float(tb["east"]),
                float(tb["north"]),
            )
        return cls(
            source=str(data.get("source", "google")),
            lon=float(data.get("lon", 0.0)),
            lat=float(data.get("lat", 0.0)),
            requested_zoom=int(data.get("requested_zoom", 0)),
            effective_zoom=int(data.get("effective_zoom", 0)),
            target_date=str(data["target_date"]) if data.get("target_date") else None,
            match_policy=str(data.get("match_policy", "on_or_before")),
            found=bool(data.get("found", False)),
            target_tile_id=str(data.get("target_tile_id", "")),
            got_tile_id=str(data["got_tile_id"]) if data.get("got_tile_id") else None,
            got_level=int(data["got_level"]) if data.get("got_level") is not None else None,
            is_fallback_zoom=bool(data.get("is_fallback_zoom", False)),
            fallback_depth=int(data.get("fallback_depth", 0)),
            is_default_layer=bool(data.get("is_default_layer", False)),
            actual_date=str(data["actual_date"]) if data.get("actual_date") else None,
            date_diff_days=int(data["date_diff_days"]) if data.get("date_diff_days") is not None else None,
            epoch=int(data["epoch"]) if data.get("epoch") is not None else None,
            provider_id=int(data["provider_id"]) if data.get("provider_id") is not None else None,
            copyright=str(data["copyright"]) if data.get("copyright") else None,
            release_num=int(data["release_num"]) if data.get("release_num") is not None else None,
            item_title=str(data["item_title"]) if data.get("item_title") else None,
            tile_bounds=bounds_tuple,
            available_dates=[str(d) for d in data.get("available_dates", []) if d],
        )


@dataclass(frozen=True)
class PointDateRecord:
    """Single historical date record at a given zoom level from `GET /api/point-dates`."""

    date: str
    source: str = ""
    epoch: int | None = None
    provider_id: int | None = None
    copyright: str | None = None
    release_num: int | None = None
    tile_id: str | None = None
    tile_bounds: tuple[float, float, float, float] | None = None

    @property
    def selector(self) -> str:
        if self.release_num is not None:
            return f"r{self.release_num}"
        return self.date

    @property
    def effective_source(self) -> str:
        if self.source in ("google", "wayback"):
            return self.source
        return "wayback" if self.release_num is not None else "google"

    @classmethod
    def from_api_dict(cls, item: dict[str, Any], default_source: str = "") -> PointDateRecord:
        tb = item.get("tile_bounds")
        bounds_tuple: tuple[float, float, float, float] | None = None
        if isinstance(tb, dict) and all(k in tb for k in ("west", "south", "east", "north")):
            bounds_tuple = (
                float(tb["west"]),
                float(tb["south"]),
                float(tb["east"]),
                float(tb["north"]),
            )
        src = str(item.get("source") or default_source or "")
        return cls(
            date=str(item.get("date", "")),
            source=src,
            epoch=int(item["epoch"]) if item.get("epoch") is not None else None,
            provider_id=int(item["provider_id"]) if item.get("provider_id") is not None else None,
            copyright=str(item["copyright"]) if item.get("copyright") else None,
            release_num=int(item["release_num"]) if item.get("release_num") is not None else None,
            tile_id=str(item["tile_id"]) if item.get("tile_id") else None,
            tile_bounds=bounds_tuple,
        )


@dataclass(frozen=True)
class PointZoomSummary:
    """Per-zoom historical tile summary returned by `GET /api/point-dates`."""

    zoom: int
    gsd_m: float
    tile_id: str
    got_tile_id: str | None
    is_fallback: bool
    tile_bounds: tuple[float, float, float, float] | None
    date_count: int
    dates: list[str]
    dated_tiles: list[PointDateRecord]

    @property
    def has_native_data(self) -> bool:
        return self.date_count > 0 and not self.is_fallback

    @property
    def latest_record(self) -> PointDateRecord | None:
        return self.dated_tiles[-1] if self.dated_tiles else None

    @classmethod
    def from_api_dict(cls, item: dict[str, Any], default_source: str = "") -> PointZoomSummary:
        tb = item.get("tile_bounds")
        bounds_tuple: tuple[float, float, float, float] | None = None
        if isinstance(tb, dict) and all(k in tb for k in ("west", "south", "east", "north")):
            bounds_tuple = (
                float(tb["west"]),
                float(tb["south"]),
                float(tb["east"]),
                float(tb["north"]),
            )
        recs = [
            PointDateRecord.from_api_dict(r, default_source=default_source)
            for r in item.get("dated_tiles", [])
            if isinstance(r, dict) and r.get("date")
        ]
        dates = [str(d) for d in item.get("dates", []) if d]
        return cls(
            zoom=int(item.get("zoom", 0)),
            gsd_m=float(item.get("gsd_m", 0.0)),
            tile_id=str(item.get("tile_id", "")),
            got_tile_id=str(item["got_tile_id"]) if item.get("got_tile_id") else None,
            is_fallback=bool(item.get("is_fallback", False)),
            tile_bounds=bounds_tuple,
            date_count=int(item.get("date_count", len(dates))),
            dates=dates,
            dated_tiles=recs,
        )


@dataclass
class PointDatesResult:
    """Parsed response from `GET /api/point-dates`."""

    source: str
    lon: float
    lat: float
    min_zoom: int
    max_zoom: int
    all_dates: list[str]
    per_zoom: list[PointZoomSummary]

    @classmethod
    def from_api_dict(cls, data: dict[str, Any]) -> PointDatesResult:
        src = str(data.get("source", "google"))
        default_rec_src = "" if src == "all" else src
        rows = [
            PointZoomSummary.from_api_dict(r, default_source=default_rec_src)
            for r in data.get("per_zoom", [])
            if isinstance(r, dict)
        ]
        rows.sort(key=lambda r: r.zoom, reverse=True)
        return cls(
            source=str(data.get("source", "google")),
            lon=float(data.get("lon", 0.0)),
            lat=float(data.get("lat", 0.0)),
            min_zoom=int(data.get("min_zoom", 0)),
            max_zoom=int(data.get("max_zoom", 0)),
            all_dates=[str(d) for d in data.get("all_dates", []) if d],
            per_zoom=rows,
        )


def gsd_meters_at_lat(lat_deg: float, zoom: int) -> float:
    """Latitude-corrected Ground Sample Distance (m/px) for Web Mercator 256px-equivalent zoom."""
    clamped_lat = max(-85.051128, min(85.051128, float(lat_deg)))
    clamped_z = max(0, min(MAX_ZOOM_LEVEL, int(zoom)))
    cos_lat = max(1e-6, abs(math.cos(math.radians(clamped_lat))))
    return WEBMERCATOR_RES_Z0_256 * cos_lat / float(1 << clamped_z)


def format_gsd(gsd_m: float) -> str:
    """Formats Ground Sample Distance cleanly as m/px or cm/px (ASCII-only)."""
    if not math.isfinite(gsd_m) or gsd_m <= 0.0:
        return "--"
    if gsd_m >= 100.0:
        return f"{gsd_m:.0f} m/px"
    if gsd_m >= 10.0:
        return f"{gsd_m:.1f} m/px"
    if gsd_m >= 1.0:
        return f"{gsd_m:.2f} m/px"
    cm = gsd_m * 100.0
    if cm >= 10.0:
        return f"{cm:.0f} cm/px"
    return f"{cm:.1f} cm/px"


def resolution_to_xyz_zoom(meters_per_pixel_3857: float) -> int:
    """Converts EPSG:3857 map units per pixel into the matching ground-resolution zoom level (0..21).

    In WMTS 512px (`GoogleMapsCompatible512`), ScaleDenominator at z0 is half of 256px, so
    QGIS fetches WMTS `z - 1` and `gehi-server` renders Keyhole `base_z = (z - 1) + 1 = z`.
    Therefore this 256px-equivalent zoom level aligns 1:1 with actual rendered source resolution
    in both WMTS 512px and XYZ 256px modes.
    """
    if not math.isfinite(meters_per_pixel_3857) or meters_per_pixel_3857 <= 0.0:
        return 12
    raw = math.log2(WEBMERCATOR_RES_Z0_256 / meters_per_pixel_3857)
    return max(0, min(MAX_ZOOM_LEVEL, int(round(raw))))


def compute_effective_lock_zoom(
    locked_zoom: int | None,
    canvas_zoom: int,
    max_delta: int = ZOOM_LOCK_MAX_DELTA,
) -> tuple[int | None, bool]:
    """Applies the anti-explosion guardrail to an active Zoom Lock.

    Returns `(effective_lock_zoom, is_suspended)`. When the user zooms far out so that
    `locked_zoom - canvas_zoom > max_delta`, the lock is temporarily paused (`(None, True)`)
    to prevent tile explosion and automatically resumes once the user zooms back in.
    """
    if locked_zoom is None:
        return None, False
    clamped = max(0, min(MAX_ZOOM_LEVEL, int(locked_zoom)))
    if clamped - int(canvas_zoom) > max_delta:
        return None, True
    return clamped, False


class PluginState(QObject):
    """Centralized reactive state shared by HUD, LayerController, IdentifyTool, and IdentifyDock."""

    sourceChanged = pyqtSignal(str)
    dateChanged = pyqtSignal(str, str)  # (date_selector, display_label)
    datesUpdated = pyqtSignal(list)  # list[DateEntry]
    datesLoadingChanged = pyqtSignal(bool)
    datesNoticeChanged = pyqtSignal(str)
    zoomLockChanged = pyqtSignal(object, bool, int)  # (locked_zoom, suspended, canvas_zoom)
    renderModeChanged = pyqtSignal(str)
    imagerySettingsChanged = pyqtSignal()
    hudVisibilityChanged = pyqtSignal(bool)
    serverStatusChanged = pyqtSignal(str, str)  # (status: stopped|starting|running|error, detail)
    throttleWarningChanged = pyqtSignal(int)
    languageChanged = pyqtSignal(str)

    def __init__(self, parent: QObject | None = None) -> None:
        super().__init__(parent)
        settings = QSettings()
        saved_mode = str(settings.value("gehi/render_mode", "wmts512") or "wmts512")
        self._source: str = "google"
        self._active_item_source: str = "google"
        self._date: str = "latest"
        self._display_date: str = ""
        self._dates: list[DateEntry] = []
        self._dates_loading: bool = False
        self._dates_notice: str = ""
        self._locked_zoom: int | None = None
        self._lock_suspended: bool = False
        self._canvas_zoom: int = 12
        self._canvas_center_lat: float = 0.0
        self._render_mode: str = saved_mode if saved_mode in VALID_RENDER_MODES else "wmts512"
        saved_policy = str(settings.value("gehi/settings/policy", "on_or_before") or "on_or_before")
        if saved_policy not in ("on_or_before", "exact", "closest", "on_or_after"):
            saved_policy = "on_or_before"
        self._policy: str = saved_policy
        try:
            saved_fb = int(settings.value("gehi/settings/fallback", 6))
        except (TypeError, ValueError):
            saved_fb = 6
        self._fallback: int = max(0, min(8, saved_fb))
        raw_df = settings.value("gehi/settings/default_fallback", True)
        self._default_fallback: bool = (
            raw_df.lower() not in ("false", "0", "no")
            if isinstance(raw_df, str)
            else bool(raw_df)
        )
        try:
            saved_q = int(settings.value("gehi/settings/quality", 88))
        except (TypeError, ValueError):
            saved_q = 88
        self._quality: int = max(40, min(100, saved_q))
        self._provider_inc: str = str(settings.value("gehi/settings/provider_inc", "") or "").strip()
        self._provider_exc: str = str(settings.value("gehi/settings/provider_exc", "") or "").strip()
        self._hud_visible: bool = False
        self._server_info: ServerInfo | None = None
        self._server_status: str = "stopped"
        self._server_detail: str = ""
        self._throttle_events: int = 0
        self._viewport_gen: int = 0

    @property
    def source(self) -> str:
        return self._source

    @property
    def active_item_source(self) -> str:
        return self._active_item_source

    @property
    def effective_render_source(self) -> str:
        """Concrete tile-serving source (`google` | `google_default` | `wayback`)."""
        if self._source in CONCRETE_SOURCES:
            return self._source
        if self._active_item_source in ("google", "wayback"):
            return self._active_item_source
        return "google"

    @property
    def date(self) -> str:
        return self._date

    @property
    def display_date(self) -> str:
        return self._display_date

    @property
    def dates(self) -> list[DateEntry]:
        return list(self._dates)

    @property
    def locked_zoom(self) -> int | None:
        return self._locked_zoom

    @property
    def lock_suspended(self) -> bool:
        return self._lock_suspended

    @property
    def effective_lock_zoom(self) -> int | None:
        eff, _ = compute_effective_lock_zoom(self._locked_zoom, self._canvas_zoom)
        return eff

    @property
    def canvas_zoom(self) -> int:
        return self._canvas_zoom

    @property
    def canvas_center_lat(self) -> float:
        return self._canvas_center_lat

    @property
    def dates_notice(self) -> str:
        return self._dates_notice

    @property
    def render_mode(self) -> str:
        return self._render_mode

    @property
    def policy(self) -> str:
        return self._policy

    @property
    def fallback(self) -> int:
        return self._fallback

    @property
    def default_fallback(self) -> bool:
        return self._default_fallback

    @property
    def quality(self) -> int:
        return self._quality

    @property
    def provider_inc(self) -> str:
        return self._provider_inc

    @property
    def provider_exc(self) -> str:
        return self._provider_exc

    @property
    def hud_visible(self) -> bool:
        return self._hud_visible

    @property
    def server_info(self) -> ServerInfo | None:
        return self._server_info

    @property
    def server_status(self) -> str:
        return self._server_status

    @property
    def throttle_events(self) -> int:
        return self._throttle_events

    def next_viewport_gen(self) -> int:
        self._viewport_gen += 1
        return self._viewport_gen

    def current_layer_spec(self, *, is_snapshot: bool = False) -> LayerSpec:
        render_src = self.effective_render_source
        return LayerSpec(
            source=render_src,
            date="latest" if render_src == "google_default" else self._date,
            render_mode=self._render_mode,
            policy=self._policy,
            fallback=self._fallback,
            lock_zoom=self.effective_lock_zoom,
            zoom_offset=0,
            default_fallback=self._default_fallback,
            quality=self._quality,
            provider_inc=self._provider_inc,
            provider_exc=self._provider_exc,
            is_snapshot=is_snapshot,
            display_date=self._display_date,
        )

    def set_source(self, source: str) -> None:
        if source not in VALID_SOURCES or source == self._source:
            return
        prev_source = self._source
        self._source = source
        if source == "all":
            if prev_source in ("google", "wayback"):
                self._active_item_source = prev_source
            else:
                self._active_item_source = "google"
                self._date = "latest"
                self._display_date = ""
        else:
            self._active_item_source = source
            # Reset Wayback r<num> selector when leaving Wayback, or non-Wayback date when switching
            if source == "google_default":
                self._date = "latest"
                self._display_date = ""
            elif source == "google" and self._date.lower().startswith("r"):
                self._date = "latest"
                self._display_date = ""
        self._dates = []
        self.sourceChanged.emit(source)
        self.datesUpdated.emit([])

    def set_date(
        self,
        date_selector: str,
        display_date: str = "",
        *,
        item_source: str = "",
    ) -> None:
        cleaned = (date_selector or "latest").strip()
        eff_display = display_date or ("" if cleaned == "latest" else cleaned)
        if self._source == "all":
            if item_source in ("google", "wayback"):
                new_item_src = item_source
            elif cleaned.lower().startswith("r"):
                new_item_src = "wayback"
            elif cleaned == "latest" and self._dates:
                last_src = self._dates[-1].source
                new_item_src = last_src if last_src in ("google", "wayback") else "google"
            else:
                matched = next(
                    (
                        e.source
                        for e in self._dates
                        if e.selector == cleaned or e.display_date == cleaned
                    ),
                    "",
                )
                new_item_src = (
                    matched
                    if matched in ("google", "wayback")
                    else (
                        self._active_item_source
                        if self._active_item_source in ("google", "wayback")
                        else "google"
                    )
                )
        else:
            new_item_src = self._source

        if (
            cleaned == self._date
            and eff_display == self._display_date
            and new_item_src == self._active_item_source
        ):
            return
        self._date = cleaned
        self._display_date = eff_display
        self._active_item_source = new_item_src
        self.dateChanged.emit(self._date, self._display_date)

    def set_dates(self, entries: list[DateEntry]) -> None:
        self._dates = list(entries)
        # Keep user's current target date intact; sync Wayback display label or latest dual-source route
        if self._date.lower().startswith("r"):
            for entry in self._dates:
                if entry.selector == self._date:
                    self._display_date = entry.display_date
                    if self._source == "all":
                        self._active_item_source = "wayback"
                    break
        elif self._source == "all" and self._date == "latest" and self._dates:
            newest_src = self._dates[-1].source
            if newest_src in ("google", "wayback"):
                self._active_item_source = newest_src
        self.datesUpdated.emit(list(self._dates))

    def set_dates_loading(self, loading: bool) -> None:
        if self._dates_loading != loading:
            self._dates_loading = loading
            self.datesLoadingChanged.emit(loading)

    def set_dates_notice(self, notice: str) -> None:
        cleaned = notice.strip()
        if self._dates_notice != cleaned:
            self._dates_notice = cleaned
            self.datesNoticeChanged.emit(cleaned)

    def set_canvas_center_lat(self, lat_deg: float) -> None:
        if math.isfinite(lat_deg):
            self._canvas_center_lat = max(-85.051128, min(85.051128, float(lat_deg)))

    def set_canvas_zoom(self, zoom: int) -> bool:
        """Updates current canvas zoom; returns True if effective lock suspension state changed."""
        clamped = max(0, min(MAX_ZOOM_LEVEL, int(zoom)))
        old_eff, old_susp = compute_effective_lock_zoom(self._locked_zoom, self._canvas_zoom)
        self._canvas_zoom = clamped
        new_eff, new_susp = compute_effective_lock_zoom(self._locked_zoom, self._canvas_zoom)
        self._lock_suspended = new_susp
        if old_eff != new_eff or old_susp != new_susp:
            self.zoomLockChanged.emit(self._locked_zoom, self._lock_suspended, self._canvas_zoom)
            return True
        return False

    def set_locked_zoom(self, zoom: int | None) -> None:
        target = None if zoom is None else max(0, min(MAX_ZOOM_LEVEL, int(zoom)))
        _, new_susp = compute_effective_lock_zoom(target, self._canvas_zoom)
        if target == self._locked_zoom and new_susp == self._lock_suspended:
            return
        self._locked_zoom = target
        self._lock_suspended = new_susp
        self.zoomLockChanged.emit(self._locked_zoom, self._lock_suspended, self._canvas_zoom)

    def toggle_zoom_lock(self) -> None:
        if self._locked_zoom is None:
            self.set_locked_zoom(self._canvas_zoom)
        else:
            self.set_locked_zoom(None)

    def set_render_mode(self, mode: str) -> None:
        if mode not in VALID_RENDER_MODES or mode == self._render_mode:
            return
        self._render_mode = mode
        QSettings().setValue("gehi/render_mode", mode)
        self.renderModeChanged.emit(mode)

    def update_imagery_settings(
        self,
        *,
        policy: str | None = None,
        fallback: int | None = None,
        default_fallback: bool | None = None,
        provider_inc: str | None = None,
        provider_exc: str | None = None,
        quality: int | None = None,
    ) -> bool:
        """Updates imagery matching/filter preferences, persists to QSettings, and emits signal."""
        changed = False
        settings = QSettings()
        if policy is not None and policy in ("on_or_before", "exact", "closest", "on_or_after"):
            if policy != self._policy:
                self._policy = policy
                settings.setValue("gehi/settings/policy", policy)
                changed = True
        if fallback is not None:
            clamped_fb = max(0, min(8, int(fallback)))
            if clamped_fb != self._fallback:
                self._fallback = clamped_fb
                settings.setValue("gehi/settings/fallback", clamped_fb)
                changed = True
        if default_fallback is not None:
            flag = bool(default_fallback)
            if flag != self._default_fallback:
                self._default_fallback = flag
                settings.setValue("gehi/settings/default_fallback", flag)
                changed = True
        if provider_inc is not None:
            cleaned_inc = provider_inc.strip()
            if cleaned_inc != self._provider_inc:
                self._provider_inc = cleaned_inc
                settings.setValue("gehi/settings/provider_inc", cleaned_inc)
                changed = True
        if provider_exc is not None:
            cleaned_exc = provider_exc.strip()
            if cleaned_exc != self._provider_exc:
                self._provider_exc = cleaned_exc
                settings.setValue("gehi/settings/provider_exc", cleaned_exc)
                changed = True
        if quality is not None:
            clamped_q = max(40, min(100, int(quality)))
            if clamped_q != self._quality:
                self._quality = clamped_q
                settings.setValue("gehi/settings/quality", clamped_q)
                changed = True
        if changed:
            self.imagerySettingsChanged.emit()
        return changed

    def set_hud_visible(self, visible: bool) -> None:
        if self._hud_visible != visible:
            self._hud_visible = visible
            self.hudVisibilityChanged.emit(visible)

    def set_server_state(self, status: str, detail: str = "", info: ServerInfo | None = None) -> None:
        self._server_status = status
        self._server_detail = detail
        if status == "running":
            self._server_info = info
        elif status == "stopped":
            self._server_info = None
        self.serverStatusChanged.emit(status, detail)

    def set_throttle_events(self, count: int) -> None:
        val = max(0, int(count))
        if val != self._throttle_events:
            self._throttle_events = val
            self.throttleWarningChanged.emit(val)

    def notify_language_changed(self, locale: str) -> None:
        self.languageChanged.emit(locale)
