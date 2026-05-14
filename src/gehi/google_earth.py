from __future__ import annotations

from dataclasses import dataclass
from datetime import date, datetime
from importlib import resources
import base64
import concurrent.futures
import math
from pathlib import Path
import re
import threading
import time
from typing import Iterable
import zlib

from google.protobuf import descriptor_pool, message_factory

from .config import AppConfig, ProxySlotConfig
from .download.segment import LocalLandingSegmentWriter
from .net import build_curl_session


DESCRIPTOR_RE = re.compile(r"FromBase64String\((.*?)\);", re.S)
CHUNK_RE = re.compile(r'"([A-Za-z0-9+/=]+)"')
DBROOT_URL = "https://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto"
QP_URL = "https://khmdb.google.com/flatfile?db=tm&qp-{path}-q.{epoch}"
ASSET_URL = "https://khmdb.google.com/flatfile?db=tm&f1-{path}-i.{epoch}-{date_hex}"
ASSET_URL_NO_PROVIDER = "https://kh.google.com/flatfile?f1-{path}-i.{epoch}"
TILE_SIZE = 256


@dataclass(frozen=True)
class Tile:
    row: int
    column: int
    level: int
    path: str
    subindex: int

    @staticmethod
    def _root_subindex(path: str) -> int:
        subindex = 0
        for i in range(1, len(path)):
            subindex *= 4
            subindex += ord(path[i]) - 0x30 + 1
        return subindex

    @classmethod
    def _subindex(cls, path: str) -> int:
        if len(path) <= 4:
            return cls._root_subindex(path)
        subindex_path = path[((len(path) - 1) // 4) * 4 :]
        return cls._root_subindex(subindex_path) + (ord(subindex_path[0]) - 0x30) * 85 + 1

    @classmethod
    def create(cls, row: int, column: int, level: int) -> "Tile":
        chars = ["0"] * (level + 1)
        rr = row
        cc = column
        for i in range(level, -1, -1):
            row_bit = rr & 1
            col_bit = cc & 1
            rr >>= 1
            cc >>= 1
            chars[i] = chr((row_bit << 1 | (row_bit ^ col_bit)) + 0x30)
        return cls(row=row, column=column, level=level, path="".join(chars), subindex=cls._subindex("".join(chars)))

    @staticmethod
    def latlong_to_rowcol(value: float, level: int) -> int:
        num_tiles = 1 << level
        row_col = math.floor((value + 180.0) / 360.0 * num_tiles)
        return min(row_col, num_tiles - 1)

    def packet_indices(self) -> list["Tile"]:
        prefixes: list[Tile] = []
        end = 4
        while end < len(self.path):
            prefixes.append(Tile.from_path(self.path[:end]))
            end += 4
        return prefixes

    @classmethod
    def from_path(cls, path: str) -> "Tile":
        row = 0
        col = 0
        for ch in path:
            cell = ord(ch) & 3
            row_bit = cell >> 1
            col_bit = row_bit ^ (cell & 1)
            row = (row << 1) | row_bit
            col = (col << 1) | col_bit
        return cls(row=row, column=col, level=len(path) - 1, path=path, subindex=cls._subindex(path))


@dataclass(frozen=True)
class ResolvedTileMetadata:
    target_tile: Tile
    got_tile: Tile
    candidate_urls: list[tuple[date, str]]
    has_node: bool = True
    cache_dirty: bool = False


@dataclass(frozen=True)
class PrefetchTileResult:
    tile: Tile
    actual_date: str
    source_url: str
    payload: bytes | None = None


@dataclass(frozen=True)
class FastPrefetchResult:
    total_tiles: int
    resolved_tiles: int
    downloaded_tiles: int
    stored_hits: int
    exact_hits: int
    failed_tiles: int
    downloaded_bytes: int


def _load_descriptor_text(proto_source_dir: Path | None, file_name: str) -> str:
    if proto_source_dir is not None:
        path = proto_source_dir / file_name
        if path.exists():
            return path.read_text(encoding="utf-8")
    return resources.files("gehi.assets").joinpath(file_name).read_text(encoding="utf-8")


def build_message_factory(proto_source_dir: Path | None) -> dict[str, type]:
    pool = descriptor_pool.DescriptorPool()
    for file_name in ("DbrootV2.cs", "Quadtreeset.cs"):
        text = _load_descriptor_text(proto_source_dir, file_name)
        match = DESCRIPTOR_RE.search(text)
        if match is None:
            raise RuntimeError(f"Could not extract protobuf descriptor from {file_name}")
        payload = base64.b64decode("".join(CHUNK_RE.findall(match.group(1))))
        pool.AddSerializedFile(payload)
    names = [
        "keyhole.dbroot.EncryptedDbRootProto",
        "keyhole.dbroot.DbRootProto",
        "keyhole.QuadtreePacket",
    ]
    return {name: message_factory.GetMessageClass(pool.FindMessageTypeByName(name)) for name in names}


class _BaseGoogleEarthClient:
    def __init__(self, config: AppConfig, proxy: ProxySlotConfig) -> None:
        self.config = config
        self.proxy = proxy
        self._message_factory = build_message_factory(config.proto_source_dir)
        self._EncryptedDbRootProto = self._message_factory["keyhole.dbroot.EncryptedDbRootProto"]
        self._DbRootProto = self._message_factory["keyhole.dbroot.DbRootProto"]
        self._QuadtreePacket = self._message_factory["keyhole.QuadtreePacket"]
        self._dbroot_key: bytes | None = None
        self._quadtree_version: int | None = None
        self._packet_cache: dict[tuple[str, int], object] = {}
        self._node_cache: dict[str, object | None] = {}
        self._candidate_cache: dict[str, tuple[tuple[date, str], ...]] = {}
        self._ordered_candidate_cache: dict[tuple[str, str, bool], tuple[tuple[date, str], ...]] = {}
        self._bbox_tiles_cache: dict[tuple[str, int], tuple[Tile, ...]] = {}
        self._state_lock = threading.RLock()
        self._thread_local = threading.local()
        self.metadata_parallelism = max(1, int(config.download_google_earth.metadata_parallelism))
        self.tile_parallelism = max(1, int(config.download_google_earth.tile_parallelism))
        self.max_candidate_attempts = max(1, int(config.download_google_earth.max_candidate_attempts))
        self._session = self._build_session()

    def _build_session(self):
        total_parallelism = max(32, self.metadata_parallelism + self.tile_parallelism)
        return build_curl_session(
            proxy_url=self.proxy.proxy_url,
            timeout_seconds=self.config.download_google_earth.timeout_seconds,
            http_protocol=self.config.download_google_earth.http_protocol,
            total_parallelism=total_parallelism,
        )

    def _network_session(self):
        session = getattr(self._thread_local, "session", None)
        if session is None:
            session = self._build_session()
            self._thread_local.session = session
        return session

    def _reset_network_session(self) -> None:
        session = getattr(self._thread_local, "session", None)
        if session is not None:
            try:
                session.close()
            except Exception:
                pass
        self._thread_local.session = self._build_session()

    def _fetch_bytes(self, url: str) -> bytes:
        last_exc: Exception | None = None
        for attempt in range(1, 4):
            try:
                response = self._network_session().get(url)
                response.raise_for_status()
                return response.content
            except Exception as exc:  # noqa: BLE001
                last_exc = exc
                text = str(exc).lower()
                retryable = any(
                    marker in text
                    for marker in ("tls", "ssl", "curl: (35)", "curl: (56)", "curl: (28)", "timed out", "timeout", "unexpected eof")
                )
                if not retryable or attempt >= 3:
                    break
                self._reset_network_session()
                time.sleep(0.3 * attempt)
        if last_exc is not None:
            raise last_exc
        raise RuntimeError(f"failed to fetch {url}")

    def _decrypt(self, data: bytes) -> bytes:
        if self._dbroot_key is None:
            raise RuntimeError("dbroot key is not initialized")
        out = bytearray(data)
        off = 16
        for idx in range(len(out)):
            out[idx] ^= self._dbroot_key[off]
            off += 1
            if (off & 7) == 0:
                off += 16
            if off >= len(self._dbroot_key):
                off = (off + 8) % 24
        return bytes(out)

    @staticmethod
    def _decompress_packet(packet: bytes) -> bytes:
        return zlib.decompress(packet[8:])

    @staticmethod
    def _date_int_to_date(value: int) -> date:
        return date(value >> 9, (value >> 5) & 0xF, value & 0x1F)

    def _ensure_dbroot_memory(self) -> None:
        if self._dbroot_key is not None and self._quadtree_version is not None:
            return
        with self._state_lock:
            if self._dbroot_key is not None and self._quadtree_version is not None:
                return
            raw = self._fetch_bytes(DBROOT_URL)
            enc = self._EncryptedDbRootProto()
            enc.ParseFromString(raw)
            self._dbroot_key = bytes(enc.encryption_data)
            dbroot_bytes = self._decompress_packet(self._decrypt(bytes(enc.dbroot_data)))
            dbroot = self._DbRootProto()
            dbroot.ParseFromString(dbroot_bytes)
            self._quadtree_version = int(dbroot.database_version.quadtree_version)

    def _fetch_packet_memory(self, tile_path: str, epoch: int):
        cache_key = (tile_path, epoch)
        cached = self._packet_cache.get(cache_key)
        if cached is not None:
            return cached
        url = QP_URL.format(path=tile_path, epoch=epoch)
        raw = self._fetch_bytes(url)
        packet_bytes = self._decompress_packet(self._decrypt(raw))
        packet = self._QuadtreePacket()
        packet.ParseFromString(packet_bytes)
        self._packet_cache[cache_key] = packet
        return packet

    def _get_node_memory(self, tile: Tile):
        cached = self._node_cache.get(tile.path)
        if tile.path in self._node_cache:
            return cached
        self._ensure_dbroot_memory()
        packet = self._fetch_packet_memory("0", int(self._quadtree_version))
        for prefix in tile.packet_indices():
            sparse = next((sn for sn in packet.sparsequadtreenode if sn.index == prefix.subindex), None)
            if sparse is None:
                self._node_cache[tile.path] = None
                return None
            if int(sparse.Node.cache_node_epoch) == 0:
                self._node_cache[tile.path] = None
                return None
            packet = self._fetch_packet_memory(prefix.path, int(sparse.Node.cache_node_epoch))
        sparse = next((sn for sn in packet.sparsequadtreenode if sn.index == tile.subindex), None)
        node = None if sparse is None else sparse.Node
        self._node_cache[tile.path] = node
        return node

    def _all_tile_candidates_memory(self, node, tile: Tile) -> list[tuple[date, str]]:
        cached = self._candidate_cache.get(tile.path)
        if cached is None:
            min_jpeg_date = 545
            base_candidates: list[tuple[date, str]] = []
            imagery_layer = next((layer for layer in node.layer if int(layer.type) == 0), None)
            dates_layers = [layer for layer in node.layer if int(layer.type) == 3 and layer.HasField("dates_layer")]
            if not dates_layers:
                if imagery_layer is not None:
                    base_candidates.append((date.min, ASSET_URL_NO_PROVIDER.format(path=tile.path, epoch=int(imagery_layer.layer_epoch))))
            else:
                for layer in dates_layers:
                    for dt in layer.dates_layer.dated_tile:
                        if int(dt.date) <= min_jpeg_date:
                            continue
                        actual_date = self._date_int_to_date(int(dt.date))
                        if int(dt.provider) != 0:
                            url = ASSET_URL.format(path=tile.path, epoch=int(dt.dated_tile_epoch), date_hex=f"{int(dt.date):x}")
                            base_candidates.append((actual_date, url))
                        elif imagery_layer is not None:
                            base_candidates.append((actual_date, ASSET_URL_NO_PROVIDER.format(path=tile.path, epoch=int(imagery_layer.layer_epoch))))
            cached = tuple(base_candidates)
            self._candidate_cache[tile.path] = cached
        return list(cached)

    def _prepare_candidates_for_task(self, *, tile_path: str, cached: tuple[tuple[date, str], ...], imagery_date: str, exact_only: bool) -> list[tuple[date, str]]:
        ordered_cache_key = (tile_path, imagery_date, bool(exact_only))
        ordered_cached = self._ordered_candidate_cache.get(ordered_cache_key)
        if ordered_cached is not None:
            return list(ordered_cached)
        desired = datetime.strptime(imagery_date, "%Y/%m/%d").date()
        if exact_only:
            exact = tuple((actual_date, url) for actual_date, url in cached if actual_date == desired)
            self._ordered_candidate_cache[ordered_cache_key] = exact
            return list(exact)
        candidates = [(abs((actual_date - desired).days), actual_date, url) for actual_date, url in cached]
        candidates.sort(key=lambda item: (item[0], item[1]))
        ordered = tuple((actual_date, url) for _, actual_date, url in candidates)
        self._ordered_candidate_cache[ordered_cache_key] = ordered
        return list(ordered)

    def _iter_bbox_tiles(self, min_lat: float, min_lon: float, max_lat: float, max_lon: float, zoom: int) -> tuple[Tile, ...]:
        min_row = Tile.latlong_to_rowcol(min_lat, zoom)
        max_row = Tile.latlong_to_rowcol(max_lat, zoom)
        min_col = Tile.latlong_to_rowcol(min_lon, zoom)
        max_col = Tile.latlong_to_rowcol(max_lon, zoom)
        return tuple(
            Tile.create(row, col, zoom)
            for row in range(max_row, min_row - 1, -1)
            for col in range(min_col, max_col + 1)
        )

    def _tiles_for_sample_bbox(
        self,
        *,
        sample_id: str,
        min_lat: float,
        min_lon: float,
        max_lat: float,
        max_lon: float,
        zoom: int,
    ) -> tuple[Tile, ...]:
        key = (sample_id, zoom)
        cached = self._bbox_tiles_cache.get(key)
        if cached is not None:
            return cached
        tiles = self._iter_bbox_tiles(min_lat, min_lon, max_lat, max_lon, zoom)
        self._bbox_tiles_cache[key] = tiles
        return tiles


class GoogleEarthScanProvider(_BaseGoogleEarthClient):
    def __init__(self, config: AppConfig, proxy: ProxySlotConfig) -> None:
        super().__init__(config, proxy)
        self._point_scan_cache: dict[tuple[float, float, int, int, str, str], dict[str, int]] = {}

    def scan_point_dates(
        self,
        *,
        lat: float,
        lon: float,
        min_zoom: int,
        max_zoom: int,
        min_date: date,
        max_date: date,
    ) -> dict[str, int]:
        cache_key = (
            round(float(lat), 12),
            round(float(lon), 12),
            int(min_zoom),
            int(max_zoom),
            min_date.isoformat(),
            max_date.isoformat(),
        )
        cached = self._point_scan_cache.get(cache_key)
        if cached is not None:
            return dict(cached)
        self._ensure_dbroot_memory()
        point_dates: dict[str, int] = {}
        for zoom in range(min_zoom, max_zoom + 1):
            tile = Tile.create(Tile.latlong_to_rowcol(lat, zoom), Tile.latlong_to_rowcol(lon, zoom), zoom)
            node = self._get_node_memory(tile)
            if node is None:
                break
            for actual_date, _url in self._all_tile_candidates_memory(node, tile):
                if actual_date.year == 1:
                    continue
                if actual_date < min_date or actual_date > max_date:
                    continue
                date_text = actual_date.strftime("%Y/%m/%d")
                point_dates[date_text] = max(point_dates.get(date_text, 0), zoom)
        self._point_scan_cache[cache_key] = dict(point_dates)
        return point_dates


class GoogleEarthFastDownloader(_BaseGoogleEarthClient):
    def __init__(self, config: AppConfig, proxy: ProxySlotConfig, segment_writer: LocalLandingSegmentWriter) -> None:
        super().__init__(config, proxy)
        self.segment_writer = segment_writer
        self._lightweight_inflight_urls: set[str] = set()

    @staticmethod
    def _is_valid_jpeg_payload(payload: bytes) -> bool:
        if len(payload) < 16:
            return False
        if not payload.startswith(b"\xff\xd8"):
            return False
        if not payload.endswith(b"\xff\xd9"):
            return False
        return b"JFIF" in payload[:32] or b"Exif" in payload[:32] or payload[2:4] == b"\xff\xe0" or payload[2:4] == b"\xff\xe1"

    def _store_tile_in_landing(self, *, tile: Tile, actual_date: str, url: str, payload: bytes, sample_id: str, imagery_date: str):
        if not self._is_valid_jpeg_payload(payload):
            raise RuntimeError("downloaded tile is not a valid jpeg payload")
        return self.segment_writer.store_tile(
            sample_id=sample_id,
            imagery_date=imagery_date,
            zoom=tile.level,
            tile_path=tile.path,
            actual_date=actual_date,
            source_url=url,
            payload=payload,
        )

    def _resolve_tile_metadata_memory(self, tile: Tile, imagery_date: str, *, exact_only: bool = False) -> ResolvedTileMetadata:
        cached_candidates = self._candidate_cache.get(tile.path)
        if cached_candidates is not None:
            ordered = self._prepare_candidates_for_task(tile_path=tile.path, cached=cached_candidates, imagery_date=imagery_date, exact_only=exact_only)
            return ResolvedTileMetadata(target_tile=tile, got_tile=tile, candidate_urls=ordered, has_node=len(cached_candidates) > 0, cache_dirty=False)
        got_tile = tile
        node = self._get_node_memory(got_tile)
        while node is None and tile.level - got_tile.level < 2 and got_tile.level >= 2:
            got_tile = type(tile).create(got_tile.row // 2, got_tile.column // 2, got_tile.level - 1)
            node = self._get_node_memory(got_tile)
        if node is None:
            return ResolvedTileMetadata(target_tile=tile, got_tile=got_tile, candidate_urls=[], has_node=False, cache_dirty=False)
        cached = tuple(self._all_tile_candidates_memory(node, got_tile))
        self._candidate_cache[got_tile.path] = cached
        ordered = self._prepare_candidates_for_task(tile_path=got_tile.path, cached=cached, imagery_date=imagery_date, exact_only=exact_only)
        return ResolvedTileMetadata(target_tile=tile, got_tile=got_tile, candidate_urls=ordered, has_node=True, cache_dirty=False)

    def _candidate_cache_gate(self, source_url: str) -> bool:
        with self._state_lock:
            if source_url in self._lightweight_inflight_urls:
                return False
            self._lightweight_inflight_urls.add(source_url)
            return True

    def _candidate_cache_release(self, source_url: str) -> None:
        with self._state_lock:
            self._lightweight_inflight_urls.discard(source_url)

    def _prefetch_tile_from_metadata_lightweight(self, *, metadata: ResolvedTileMetadata, imagery_date: str) -> PrefetchTileResult | None:
        if not metadata.candidate_urls:
            return None
        tile = metadata.target_tile
        for actual_date, url in metadata.candidate_urls[: self.max_candidate_attempts]:
            actual_date_str = actual_date.strftime("%Y/%m/%d")
            if not self._candidate_cache_gate(url):
                continue
            try:
                raw = self._fetch_bytes(url)
                jpeg_payload = self._decrypt(raw)
                if not self._is_valid_jpeg_payload(jpeg_payload):
                    continue
                return PrefetchTileResult(tile=tile, actual_date=actual_date_str, source_url=url, payload=jpeg_payload)
            except Exception:
                continue
            finally:
                self._candidate_cache_release(url)
        return None

    def prefetch_bbox_task_fast(
        self,
        *,
        sample_id: str,
        imagery_date: str,
        zoom: int,
        min_lat: float,
        min_lon: float,
        max_lat: float,
        max_lon: float,
        progress_callback=None,
    ) -> FastPrefetchResult:
        self._ensure_dbroot_memory()
        tiles = self._tiles_for_sample_bbox(sample_id=sample_id, min_lat=min_lat, min_lon=min_lon, max_lat=max_lat, max_lon=max_lon, zoom=zoom)
        total = len(tiles)
        if progress_callback is not None:
            progress_callback("tiles-ready", total, total, f"tile-list ready z{zoom}")
        metadata_executor = concurrent.futures.ThreadPoolExecutor(max_workers=self.metadata_parallelism)
        tile_executor = concurrent.futures.ThreadPoolExecutor(max_workers=self.tile_parallelism)
        metadata_futures: dict[concurrent.futures.Future[ResolvedTileMetadata], Tile] = {}
        tile_futures: dict[concurrent.futures.Future[PrefetchTileResult | None], Tile] = {}
        resolved_tiles = 0
        completed_tiles = 0
        downloaded_tiles = 0
        stored_hits = 0
        exact_hits = 0
        failed_tiles = 0
        downloaded_bytes = 0
        download_started_at = time.time()
        try:
            for tile in tiles:
                metadata_futures[metadata_executor.submit(self._resolve_tile_metadata_memory, tile, imagery_date, exact_only=False)] = tile
            if progress_callback is not None:
                progress_callback("metadata-loading", 0, total, f"pending={len(metadata_futures)}")
            while metadata_futures or tile_futures:
                done, _ = concurrent.futures.wait(list(metadata_futures) + list(tile_futures), return_when=concurrent.futures.FIRST_COMPLETED)
                for future in done:
                    if future in metadata_futures:
                        tile = metadata_futures.pop(future)
                        try:
                            metadata = future.result()
                        except Exception:
                            resolved_tiles += 1
                            failed_tiles += 1
                            continue
                        resolved_tiles += 1
                        tile_futures[tile_executor.submit(self._prefetch_tile_from_metadata_lightweight, metadata=metadata, imagery_date=imagery_date)] = metadata.target_tile
                        if progress_callback is not None and (
                            resolved_tiles == total or resolved_tiles % max(16, self.metadata_parallelism * 2) == 0
                        ):
                            progress_callback("metadata-resolved", resolved_tiles, total, f"pending={len(metadata_futures)}")
                        continue
                    tile = tile_futures.pop(future)
                    try:
                        result = future.result()
                    except Exception:
                        result = None
                    completed_tiles += 1
                    if result is None or result.payload is None:
                        failed_tiles += 1
                    else:
                        queued_tile = self._store_tile_in_landing(
                            tile=result.tile,
                            actual_date=result.actual_date,
                            url=result.source_url,
                            payload=result.payload,
                            sample_id=sample_id,
                            imagery_date=imagery_date,
                        )
                        if queued_tile is not None:
                            downloaded_tiles += 1
                            stored_hits += 1
                            downloaded_bytes += len(result.payload)
                            if result.actual_date == imagery_date:
                                exact_hits += 1
                    if progress_callback is not None and (
                        completed_tiles == total or completed_tiles % max(16, self.tile_parallelism * 2) == 0
                    ):
                        elapsed = max(time.time() - download_started_at, 0.001)
                        avg_mbps = downloaded_bytes / elapsed / 1024 / 1024
                        progress_callback(
                            "tile-downloading",
                            completed_tiles,
                            total,
                            f"hits={stored_hits} downloaded={downloaded_tiles} bytes={downloaded_bytes} avg_mbps={avg_mbps:.2f} failed={failed_tiles}",
                        )
        finally:
            metadata_executor.shutdown(wait=True, cancel_futures=True)
            tile_executor.shutdown(wait=True, cancel_futures=True)
        return FastPrefetchResult(
            total_tiles=total,
            resolved_tiles=resolved_tiles,
            downloaded_tiles=downloaded_tiles,
            stored_hits=stored_hits,
            exact_hits=exact_hits,
            failed_tiles=failed_tiles,
            downloaded_bytes=downloaded_bytes,
        )
