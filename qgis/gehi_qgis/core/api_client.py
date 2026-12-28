"""Async Qt QNetworkAccessManager client for local `gehi serve` REST APIs.

Zero external Python dependencies; generation-tracked requests automatically abort
superseded in-flight replies so rapid panning or timeline scrubbing stays responsive.
"""

from __future__ import annotations

import json
from collections import deque
from typing import Any
from urllib.parse import urlencode

from qgis.PyQt.QtCore import QObject, QUrl, pyqtSignal
from qgis.PyQt.QtNetwork import QNetworkAccessManager, QNetworkReply, QNetworkRequest

from ..compat import KnownHeaders, NetworkAttribute, NetworkError, configure_loopback_nam
from .state import DateEntry, IdentifyResult, PointDatesResult, ServerInfo

_FILMSTRIP_MAX_CONCURRENCY = 4


class GehiApiClient(QObject):
    """Non-blocking HTTP client communicating with the local `gehi serve` process."""

    datesReady = pyqtSignal(int, str, list)  # (generation, source, list[DateEntry])
    datesBudgetExceeded = pyqtSignal(int, str)  # (generation, source)
    datesFailed = pyqtSignal(int, str)
    pointDatesReady = pyqtSignal(int, object)  # (generation, PointDatesResult)
    pointDatesFailed = pyqtSignal(int, str)
    identifyReady = pyqtSignal(int, object)  # (generation, IdentifyResult)
    identifyFailed = pyqtSignal(int, str)
    hoverIdentifyReady = pyqtSignal(int, object)  # (generation, IdentifyResult)
    filmstripTileReady = pyqtSignal(int, str, bytes)  # (generation, date_selector, img_bytes)
    filmstripTileFailed = pyqtSignal(int, str)  # (generation, date_selector)
    qaGridReady = pyqtSignal(int, dict)  # (generation, qa_payload)
    qaGridFailed = pyqtSignal(int, str)
    metricsReady = pyqtSignal(dict)

    def __init__(self, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self._nam = configure_loopback_nam(QNetworkAccessManager(self))
        self._server: ServerInfo | None = None
        self._slots: dict[str, QNetworkReply] = {}
        self._gens: dict[str, int] = {}

        # Bounded-concurrency queue for Point Filmstrip thumbnails
        self._filmstrip_gen: int = 0
        self._filmstrip_queue: deque[tuple[int, str, QUrl]] = deque()
        self._filmstrip_active: dict[QNetworkReply, tuple[int, str]] = {}

    def set_server(self, info: ServerInfo | None) -> None:
        self._server = info
        if info is None:
            self.abort_all()

    def abort_all(self) -> None:
        for slot in list(self._slots.keys()):
            self._abort_slot(slot)
        self.abort_filmstrip()

    def abort_filmstrip(self) -> None:
        self._filmstrip_gen += 1
        self._filmstrip_queue.clear()
        for reply in list(self._filmstrip_active.keys()):
            self._filmstrip_active.pop(reply, None)
            try:
                reply.abort()
            except Exception:
                pass
            reply.deleteLater()

    def _next_gen(self, slot: str) -> int:
        val = self._gens.get(slot, 0) + 1
        self._gens[slot] = val
        return val

    def _abort_slot(self, slot: str) -> None:
        old = self._slots.pop(slot, None)
        if old is not None:
            try:
                old.abort()
            except Exception:
                pass
            old.deleteLater()

    def _make_request(self, path: str, query: dict[str, Any] | None = None) -> QNetworkRequest | None:
        if self._server is None:
            return None
        url_str = f"{self._server.url}{path}"
        if query:
            clean = {k: str(v) for k, v in query.items() if v is not None and str(v) != ""}
            if clean:
                url_str = f"{url_str}?{urlencode(clean)}"
        req = QNetworkRequest(QUrl(url_str))
        if self._server.token:
            req.setRawHeader(b"X-GEHi-Token", self._server.token.encode("utf-8"))
        return req

    def fetch_dates(
        self,
        bbox_wgs84: tuple[float, float, float, float],
        zoom: int,
        source: str,
        fallback: int = 0,
    ) -> int:
        """Queries `GET /api/dates` for available dates in the current viewport."""
        api_source = "google" if source == "google_default" else source
        gen = self._next_gen("dates")
        self._abort_slot("dates")

        west, south, east, north = bbox_wgs84
        bbox_str = f"{west:.6f},{south:.6f},{east:.6f},{north:.6f}"
        req = self._make_request(
            "/api/dates",
            {
                "bbox": bbox_str,
                "z": max(0, min(21, int(zoom))),
                "source": api_source,
                "fallback": max(0, min(8, int(fallback))),
            },
        )
        if req is None:
            return gen

        reply = self._nam.get(req)
        self._slots["dates"] = reply
        reply.finished.connect(lambda r=reply, g=gen, s=source: self._on_dates_finished(r, g, s))
        return gen

    def _on_dates_finished(self, reply: QNetworkReply, gen: int, source: str) -> None:
        if self._slots.get("dates") is reply:
            self._slots.pop("dates", None)
        err = reply.error()
        status_attr = reply.attribute(NetworkAttribute.HttpStatusCode)
        http_status = int(status_attr) if status_attr is not None else 0
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if gen != self._gens.get("dates", 0) or err == NetworkError.OperationCanceledError:
            return
        if http_status == 422:
            self.datesBudgetExceeded.emit(gen, source)
            return
        if err != NetworkError.NoError:
            self.datesFailed.emit(gen, err_str)
            return
        try:
            payload = json.loads(raw.decode("utf-8"))
            timeline = payload.get("timeline", [])
            entries = [
                DateEntry.from_timeline_dict(item)
                for item in timeline
                if isinstance(item, dict) and item.get("date")
            ]
            # Sort chronologically ascending
            entries.sort(key=lambda e: (e.date, e.release_num or 0))
            self.datesReady.emit(gen, source, entries)
        except Exception as exc:
            self.datesFailed.emit(gen, str(exc))

    def post_viewport(
        self,
        center_lon: float,
        center_lat: float,
        zoom: int,
        generation: int,
    ) -> None:
        """Reports current viewport center & generation to `POST /api/viewport`."""
        self._abort_slot("viewport")
        req = self._make_request("/api/viewport")
        if req is None:
            return
        req.setHeader(KnownHeaders.ContentTypeHeader, "application/json")
        body = json.dumps(
            {
                "center_lon": center_lon,
                "center_lat": center_lat,
                "zoom": max(0, min(21, int(zoom))),
                "gen": int(generation),
            },
            separators=(",", ":"),
        ).encode("utf-8")
        reply = self._nam.post(req, body)
        self._slots["viewport"] = reply
        reply.finished.connect(lambda r=reply: self._cleanup_fire_and_forget("viewport", r))

    def post_prefetch(
        self,
        bbox_wgs84: tuple[float, float, float, float],
        zoom: int,
        source: str,
        dates: list[str],
        *,
        tile_size: int = 512,
        policy: str = "on_or_before",
        fallback: int = 6,
        lock_zoom: int | None = None,
        generation: int | None = None,
    ) -> None:
        """Triggers strict current-viewport-only background warm-up via `POST /api/prefetch`."""
        if not dates:
            return
        self._abort_slot("prefetch")
        req = self._make_request("/api/prefetch")
        if req is None:
            return
        req.setHeader(KnownHeaders.ContentTypeHeader, "application/json")
        west, south, east, north = bbox_wgs84
        # For 512px WMTS, server computes base_z = xyz_z + 1; pass z - 1 so prefetched 512px tiles
        # match exact WMTS TileMatrix keys requested by QGIS.
        eff_z = max(0, int(zoom) - 1) if tile_size == 512 else max(0, min(21, int(zoom)))
        payload: dict[str, Any] = {
            "bbox": f"{west:.6f},{south:.6f},{east:.6f},{north:.6f}",
            "z": eff_z,
            "source": source,
            "dates": dates,
            "policy": policy,
            "fallback": max(0, min(8, int(fallback))),
            "tile_size": 512 if tile_size == 512 else 256,
            "prefetch_neighbor_packets": False,
        }
        if lock_zoom is not None:
            payload["lock_zoom"] = int(lock_zoom)
        if generation is not None:
            payload["gen"] = int(generation)
        body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        reply = self._nam.post(req, body)
        self._slots["prefetch"] = reply
        reply.finished.connect(lambda r=reply: self._cleanup_fire_and_forget("prefetch", r))

    def _cleanup_fire_and_forget(self, slot: str, reply: QNetworkReply) -> None:
        if self._slots.get(slot) is reply:
            self._slots.pop(slot, None)
        reply.deleteLater()

    def fetch_point_dates(
        self,
        lon: float,
        lat: float,
        source: str,
        *,
        min_zoom: int = 10,
        max_zoom: int = 20,
        fallback: int = 0,
    ) -> int:
        """Queries `GET /api/point-dates` for cross-zoom historical tile distribution at `(lon, lat)`."""
        api_source = "google" if source == "google_default" else source
        gen = self._next_gen("point_dates")
        self._abort_slot("point_dates")

        req = self._make_request(
            "/api/point-dates",
            {
                "lon": f"{lon:.7f}",
                "lat": f"{lat:.7f}",
                "source": api_source,
                "min_zoom": max(0, min(21, int(min_zoom))),
                "max_zoom": max(0, min(21, int(max_zoom))),
                "fallback": max(0, min(8, int(fallback))),
            },
        )
        if req is None:
            return gen

        reply = self._nam.get(req)
        self._slots["point_dates"] = reply
        reply.finished.connect(
            lambda r=reply, g=gen: self._on_point_dates_finished(r, g)
        )
        return gen

    def _on_point_dates_finished(self, reply: QNetworkReply, gen: int) -> None:
        if self._slots.get("point_dates") is reply:
            self._slots.pop("point_dates", None)
        err = reply.error()
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if gen != self._gens.get("point_dates", 0) or err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError:
            self.pointDatesFailed.emit(gen, err_str)
            return
        try:
            payload = json.loads(raw.decode("utf-8"))
            if isinstance(payload, dict) and payload.get("ok"):
                self.pointDatesReady.emit(gen, PointDatesResult.from_api_dict(payload))
            else:
                self.pointDatesFailed.emit(gen, "Unexpected /api/point-dates payload")
        except Exception as exc:
            self.pointDatesFailed.emit(gen, str(exc))

    def fetch_identify(
        self,
        lon: float,
        lat: float,
        zoom: int,
        source: str,
        date: str,
        *,
        policy: str = "on_or_before",
        fallback: int = 6,
        lock_zoom: int | None = None,
        default_fallback: bool = True,
        provider_inc: str = "",
        provider_exc: str = "",
        hover: bool = False,
    ) -> int:
        """Queries `GET /api/identify` for tile metadata at `(lon, lat)`."""
        slot = "hover_identify" if hover else "identify"
        gen = self._next_gen(slot)
        self._abort_slot(slot)

        params: dict[str, Any] = {
            "lon": f"{lon:.7f}",
            "lat": f"{lat:.7f}",
            "z": max(0, min(21, int(zoom))),
            "source": source,
            "date": date or "latest",
            "policy": policy,
            "fallback": max(0, min(8, int(fallback))),
            "default_fallback": "true" if default_fallback else "false",
        }
        if lock_zoom is not None:
            params["lock_zoom"] = int(lock_zoom)
        if provider_inc.strip():
            params["provider_inc"] = provider_inc.strip()
        if provider_exc.strip():
            params["provider_exc"] = provider_exc.strip()

        req = self._make_request("/api/identify", params)
        if req is None:
            return gen

        reply = self._nam.get(req)
        self._slots[slot] = reply
        reply.finished.connect(
            lambda r=reply, g=gen, s=slot, h=hover: self._on_identify_finished(r, g, s, h)
        )
        return gen

    def _on_identify_finished(
        self, reply: QNetworkReply, gen: int, slot: str, hover: bool
    ) -> None:
        if self._slots.get(slot) is reply:
            self._slots.pop(slot, None)
        err = reply.error()
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if gen != self._gens.get(slot, 0) or err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError:
            if not hover:
                self.identifyFailed.emit(gen, err_str)
            return
        try:
            payload = json.loads(raw.decode("utf-8"))
            ident_dict = payload.get("identify")
            if isinstance(ident_dict, dict):
                res = IdentifyResult.from_api_dict(ident_dict)
                if hover:
                    self.hoverIdentifyReady.emit(gen, res)
                else:
                    self.identifyReady.emit(gen, res)
        except Exception as exc:
            if not hover:
                self.identifyFailed.emit(gen, str(exc))

    def fetch_filmstrip_batch(
        self,
        lon: float,
        lat: float,
        zoom: int,
        source: str,
        dates: list[str] | list[tuple[str, str]],
        *,
        size: int = 160,
        policy: str = "on_or_before",
        fallback: int = 4,
        lock_zoom: int | None = None,
    ) -> int:
        """Queues bounded-concurrency (<= 4) `/api/filmstrip/tile` requests for the Identify dock.

        Each entry in `dates` may be a bare `date_selector` string (using `source`) or a
        `(date_selector, item_source)` pair for mixed dual-source filmstrips.
        """
        self.abort_filmstrip()
        gen = self._filmstrip_gen
        if self._server is None or not dates:
            return gen

        for item in dates:
            if isinstance(item, tuple):
                date_sel, item_src = item[0], item[1]
                card_key = f"{item_src}:{date_sel}"
            else:
                date_sel = item
                item_src = source
                card_key = date_sel
            params: dict[str, Any] = {
                "lon": f"{lon:.7f}",
                "lat": f"{lat:.7f}",
                "z": max(0, min(21, int(zoom))),
                "source": item_src,
                "date": date_sel,
                "policy": policy,
                "fallback": max(0, min(8, int(fallback))),
                "size": max(64, min(512, int(size))),
                "ext": "auto",
            }
            if lock_zoom is not None:
                params["lock_zoom"] = int(lock_zoom)
            url_str = f"{self._server.url}/api/filmstrip/tile?{urlencode(params)}"
            self._filmstrip_queue.append((gen, card_key, QUrl(url_str)))

        self._pump_filmstrip_queue()
        return gen

    def _pump_filmstrip_queue(self) -> None:
        if self._server is None:
            self._filmstrip_queue.clear()
            return
        while len(self._filmstrip_active) < _FILMSTRIP_MAX_CONCURRENCY and self._filmstrip_queue:
            gen, date_sel, url = self._filmstrip_queue.popleft()
            if gen != self._filmstrip_gen:
                continue
            req = QNetworkRequest(url)
            if self._server.token:
                req.setRawHeader(b"X-GEHi-Token", self._server.token.encode("utf-8"))
            reply = self._nam.get(req)
            self._filmstrip_active[reply] = (gen, date_sel)
            reply.finished.connect(lambda r=reply: self._on_filmstrip_finished(r))

    def _on_filmstrip_finished(self, reply: QNetworkReply) -> None:
        meta = self._filmstrip_active.pop(reply, None)
        err = reply.error()
        raw = bytes(reply.readAll())
        reply.deleteLater()

        if meta is not None:
            gen, date_sel = meta
            if gen == self._filmstrip_gen and err != NetworkError.OperationCanceledError:
                if err == NetworkError.NoError and raw:
                    self.filmstripTileReady.emit(gen, date_sel, raw)
                else:
                    self.filmstripTileFailed.emit(gen, date_sel)

        self._pump_filmstrip_queue()

    def fetch_metrics(self) -> None:
        """Silently polls `GET /api/metrics` for throttle/health telemetry."""
        if "metrics" in self._slots:
            return
        req = self._make_request("/api/metrics")
        if req is None:
            return
        reply = self._nam.get(req)
        self._slots["metrics"] = reply
        reply.finished.connect(lambda r=reply: self._on_metrics_finished(r))

    def _on_metrics_finished(self, reply: QNetworkReply) -> None:
        if self._slots.get("metrics") is reply:
            self._slots.pop("metrics", None)
        err = reply.error()
        raw = bytes(reply.readAll())
        reply.deleteLater()
        if err != NetworkError.NoError:
            return
        try:
            payload = json.loads(raw.decode("utf-8"))
            if isinstance(payload, dict):
                self.metricsReady.emit(payload)
        except Exception:
            pass

    def fetch_qa_grid(
        self,
        bbox_wgs84: tuple[float, float, float, float],
        zoom: int,
        source: str,
        date: str,
        *,
        policy: str = "on_or_before",
        fallback: int = 6,
        lock_zoom: int | None = None,
        default_fallback: bool = True,
        provider_inc: str = "",
        provider_exc: str = "",
    ) -> int:
        """Queries `GET /api/qa-grid` for viewport per-tile provenance polygons."""
        gen = self._next_gen("qa_grid")
        self._abort_slot("qa_grid")
        west, south, east, north = bbox_wgs84
        params: dict[str, Any] = {
            "bbox": f"{west:.6f},{south:.6f},{east:.6f},{north:.6f}",
            "z": max(0, min(21, int(zoom))),
            "source": source,
            "date": date or "latest",
            "policy": policy,
            "fallback": max(0, min(8, int(fallback))),
            "default_fallback": "true" if default_fallback else "false",
        }
        if lock_zoom is not None:
            params["lock_zoom"] = int(lock_zoom)
        if provider_inc.strip():
            params["provider_inc"] = provider_inc.strip()
        if provider_exc.strip():
            params["provider_exc"] = provider_exc.strip()
        req = self._make_request("/api/qa-grid", params)
        if req is None:
            return gen
        reply = self._nam.get(req)
        self._slots["qa_grid"] = reply
        reply.finished.connect(lambda r=reply, g=gen: self._on_qa_grid_finished(r, g))
        return gen

    def _on_qa_grid_finished(self, reply: QNetworkReply, gen: int) -> None:
        if self._slots.get("qa_grid") is reply:
            self._slots.pop("qa_grid", None)
        err = reply.error()
        raw = bytes(reply.readAll())
        err_str = reply.errorString()
        reply.deleteLater()

        if gen != self._gens.get("qa_grid", 0) or err == NetworkError.OperationCanceledError:
            return
        if err != NetworkError.NoError:
            self.qaGridFailed.emit(gen, err_str)
            return
        try:
            payload = json.loads(raw.decode("utf-8"))
            if isinstance(payload, dict):
                self.qaGridReady.emit(gen, payload)
            else:
                self.qaGridFailed.emit(gen, "Invalid QA grid payload")
        except Exception as exc:
            self.qaGridFailed.emit(gen, str(exc))
