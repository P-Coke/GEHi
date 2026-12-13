from __future__ import annotations

import datetime
import os
from collections.abc import Callable, Iterable, Mapping, Sequence
from types import TracebackType
from typing import Any, Literal, Protocol, TypedDict

import numpy as np
from numpy.typing import NDArray

__version__: str

# ---------------------------------------------------------------------------
# Input Type Aliases
# ---------------------------------------------------------------------------

class GeoInterface(Protocol):
    @property
    def __geo_interface__(self) -> Mapping[str, Any]: ...

PathLike = str | os.PathLike[str]
BBoxTuple = tuple[float, float, float, float]
AoiInput = BBoxTuple | Sequence[float] | Mapping[str, Any] | str | os.PathLike[str] | GeoInterface
DateInput = str | datetime.date | datetime.datetime | int
FeaturesInput = PathLike | Mapping[str, Any] | Iterable[Mapping[str, Any]]

CacheModeStr = Literal["meta", "meta_only", "full", "off"]
MatchPolicyStr = Literal["exact", "on_or_before", "closest_before", "closest", "on_or_after", "closest_after"]
CompressionStr = Literal["deflate", "zstd", "lzw", "jpeg", "jpeg_passthrough", "jpeg-passthrough", "none"]
ResampleModeStr = Literal["nearest", "bilinear"]
BigTiffModeStr = Literal["auto", "force", "classic"]
CacheClearScopeStr = Literal["all", "dbroot", "packets", "tiles", "negative"]
SourceStr = Literal["google", "wayback", "all"]
DownloadSourceStr = Literal["google", "wayback"]
PackFormatStr = Literal["tif", "gpkg", "mbtiles"]

# ---------------------------------------------------------------------------
# Structured Return Types
# ---------------------------------------------------------------------------

class BBoxDict(TypedDict):
    west: float
    south: float
    east: float
    north: float

class FeatureDict(TypedDict):
    id: str
    properties: dict[str, Any]
    bounds: BBoxDict
    geometry: dict[str, Any]

class KeyholeTileDict(TypedDict):
    path: str
    row: int
    col: int
    level: int
    subindex: int
    bounds: BBoxDict
    center: tuple[float, float]

class DatedTileRecordDict(TypedDict):
    date: str
    packed_date: int
    epoch: int
    provider: int
    is_default_layer: bool

class TilePlanDict(TypedDict):
    target_tile: KeyholeTileDict
    got_tile: KeyholeTileDict | None
    record: DatedTileRecordDict | None
    candidates: list[DatedTileRecordDict]
    url: str | None
    is_fallback_zoom: bool
    is_exact_date: bool
    is_cached: bool
    copyright: str | None

class FetchedTileDict(TypedDict):
    plan: TilePlanDict
    actual_record: DatedTileRecordDict | None
    date: str | None
    jpeg: bytes | None
    array: NDArray[np.uint8] | None
    from_cache: bool
    error: str | None

class RasterMetaDict(TypedDict):
    width: int
    height: int
    bands: int
    crs: str
    geotransform: list[float]
    bounds: BBoxDict
    pixel_size: float
    total_tiles: int
    resolved_tiles: int
    missing_tiles: int
    actual_dates: list[str]

class XyzTileMetaDict(TypedDict):
    z: int
    x: int
    y: int
    bounds: BBoxDict
    source_tiles: int
    actual_dates: list[str]

class ProgressEventDict(TypedDict):
    phase: Literal["db_root", "resolving_packets", "fetching_tiles", "writing_raster", "reprojecting", "completed"]
    completed: int
    total: int
    failed: int
    cached: int
    bytes_downloaded: int
    message: str

class PacketNodeDict(TypedDict):
    cache_node_epoch: int
    default_imagery_epoch: int
    dated_tiles: list[DatedTileRecordDict]

class QuadtreePacketDict(TypedDict):
    packet_epoch: int
    nodes: dict[int, PacketNodeDict]

class SelectionRuleSpec(TypedDict, total=False):
    feature_id: str | None
    kind: Literal["exact_dates", "date_window", "yearly", "latest_n"]
    dates: Sequence[DateInput]
    n: int
    from_year: int
    to_year: int
    season_from: tuple[int, int] | str | None
    season_to: tuple[int, int] | str | None
    pick: Literal["best_coverage", "latest", "all"] | Mapping[str, DateInput] | str
    min_coverage: float
    rule: Mapping[str, Any]

class BatchTaskSpec(TypedDict, total=False):
    id: str
    source: DownloadSourceStr | Literal["google_earth", "esri_wayback"]
    aoi: AoiInput
    zoom: int
    out_path: PathLike
    date: DateInput | None
    match_policy: MatchPolicyStr
    fallback_levels: int
    compression: CompressionStr
    jpeg_quality: int
    alpha: bool
    clip_aoi: bool
    target_crs: str | None
    max_tiles: int | None
    preview_png: PathLike | None
    provenance_json: bool | PathLike | None
    world_file: bool
    overwrite: bool
    resample_mode: ResampleModeStr
    bigtiff: BigTiffModeStr
    max_date_diff_days: int | None
    force_no_limit: bool
    max_raster_mb: int | None

ProgressCallback = Callable[[ProgressEventDict], Any]

# ---------------------------------------------------------------------------
# Exception Hierarchy
# ---------------------------------------------------------------------------

class GehiError(Exception):
    """Base exception for all GEHi errors."""

    code: str
    retryable: bool
    hint: str
    message: str
    details: Any

class InvalidInputError(GehiError): ...
class NoDataError(GehiError): ...
class BudgetExceededError(GehiError): ...
class RateLimitedError(GehiError): ...
class NetworkError(GehiError): ...
class ProtocolError(GehiError): ...
class IoError(GehiError): ...
class CancelledError(GehiError): ...

# ---------------------------------------------------------------------------
# Offline Math & Vector Reader Functions
# ---------------------------------------------------------------------------

def lonlat_to_tile(lon: float, lat: float, level: int) -> KeyholeTileDict: ...
def tile_from_path(path: str) -> KeyholeTileDict: ...
def tile_from_row_col(row: int, col: int, level: int) -> KeyholeTileDict: ...
def aoi_to_tiles(aoi: AoiInput, zoom: int) -> list[KeyholeTileDict]: ...
def tiles_to_packet_prefixes(paths: Iterable[str | Mapping[str, Any]]) -> list[str]: ...
def read_features(path: PathLike, id_field: str | None = None) -> list[FeatureDict]: ...
def export_stac(
    items: PathLike | Mapping[str, Any] | Iterable[PathLike | Mapping[str, Any]],
    out_path: PathLike,
    collection_id: str = "gehi-collection",
    title: str = "GEHi Imagery Collection",
    description: str = "STAC 1.0.0 collection exported by GEHi",
    overwrite: bool = False,
) -> dict[str, Any]: ...

# ---------------------------------------------------------------------------
# Client
# ---------------------------------------------------------------------------

class Client:
    """High-performance Google Earth & Esri Wayback Historical Imagery client backed by Rust + Tokio."""

    def __init__(
        self,
        cache_dir: PathLike | None = None,
        cache_mode: CacheModeStr = "meta",
        proxies: Sequence[str] | None = None,
        proxy_file: PathLike | None = None,
        include_direct: bool = False,
        direct: bool | None = None,
        connections: int = 8,
        min_concurrency: int = 16,
        initial_concurrency: int = 48,
        max_concurrency: int = 512,
        max_cache_gb: float = 10.0,
        timeout_secs: float = 30.0,
        l1_packet_mb: int = 128,
        l1_tile_mb: int = 64,
        dbroot_ttl_secs: int = 21600,
        default_max_tiles: int | None = 5000,
        max_raster_mb: int = 512,
        max_retries: int = 3,
        max_rps: float | None = None,
        disable_system_proxy: bool = False,
        gdalwarp_bin: PathLike | None = None,
        allow_custom_hosts: bool = False,
        base_url_override: str | None = None,
        wayback_config_url: str | None = None,
        wayback_tilemap_base_url: str | None = None,
    ) -> None: ...

    def __enter__(self) -> Client: ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None = None,
        exc_val: BaseException | None = None,
        exc_tb: TracebackType | None = None,
    ) -> bool: ...
    def close(self) -> None: ...

    # Tier 1: High-Level API
    def doctor(self) -> dict[str, Any]: ...
    def query_point(
        self,
        lon: float,
        lat: float,
        min_zoom: int,
        max_zoom: int | None = None,
        fallback_levels: int = 0,
        source: SourceStr = "google",
    ) -> dict[str, Any]: ...
    def query_availability(
        self,
        aoi: AoiInput,
        zoom: int,
        date_from: DateInput | None = None,
        date_to: DateInput | None = None,
        min_coverage: float = 0.0,
        include_geojson: bool = False,
        fallback_levels: int = 0,
        source: SourceStr = "google",
    ) -> dict[str, Any]: ...
    def query_catalog(
        self,
        features: FeaturesInput,
        zoom: int,
        source: SourceStr = "google",
        date_from: DateInput | None = None,
        date_to: DateInput | None = None,
        min_coverage: float = 0.0,
        provider_include: Sequence[str] | None = None,
        provider_exclude: Sequence[str] | None = None,
        fallback_levels: int = 0,
        max_tiles: int | None = None,
        force_no_limit: bool = False,
        id_field: str | None = None,
        out_csv: PathLike | None = None,
        out_matrix: PathLike | None = None,
    ) -> dict[str, Any]: ...
    def compile_selection(
        self,
        catalog_or_features: Mapping[str, Any] | FeaturesInput,
        rules: Iterable[SelectionRuleSpec | Mapping[str, Any]],
        zoom: int | None = None,
        out_dir: PathLike = ".",
        features: FeaturesInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        compression: CompressionStr = "jpeg_passthrough",
        jpeg_quality: int = 85,
        alpha: bool = False,
        clip_aoi: bool = False,
        target_crs: str | None = None,
        max_tiles: int | None = None,
        overwrite: bool = False,
        max_raster_mb: int | None = None,
        id_field: str | None = None,
    ) -> list[BatchTaskSpec]: ...
    def compile_from_catalog_csv(
        self,
        csv_path: PathLike,
        features: FeaturesInput,
        zoom: int | None = None,
        out_dir: PathLike = ".",
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        compression: CompressionStr = "jpeg_passthrough",
        jpeg_quality: int = 85,
        alpha: bool = False,
        clip_aoi: bool = False,
        target_crs: str | None = None,
        max_tiles: int | None = None,
        overwrite: bool = False,
        max_raster_mb: int | None = None,
        id_field: str | None = None,
    ) -> list[BatchTaskSpec]: ...
    def plan(
        self,
        aoi: AoiInput,
        zoom: int,
        date: DateInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        max_tiles: int | None = None,
        max_date_diff_days: int | None = None,
        force_no_limit: bool = False,
        source: DownloadSourceStr = "google",
    ) -> dict[str, Any]: ...
    def download_geotiff(
        self,
        aoi: AoiInput,
        zoom: int,
        date: DateInput | None,
        out_path: PathLike,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        compression: CompressionStr = "jpeg_passthrough",
        jpeg_quality: int = 85,
        alpha: bool = False,
        clip_aoi: bool = False,
        target_crs: str | None = None,
        max_tiles: int | None = None,
        preview_png: PathLike | None = None,
        provenance_json: bool | PathLike | None = None,
        world_file: bool = False,
        overwrite: bool = False,
        progress_cb: ProgressCallback | None = None,
        resample_mode: ResampleModeStr = "nearest",
        bigtiff: BigTiffModeStr = "auto",
        max_date_diff_days: int | None = None,
        force_no_limit: bool = False,
        source: DownloadSourceStr = "google",
        pack: PackFormatStr = "tif",
        overviews: bool = False,
        cog: bool = False,
        max_raster_mb: int | None = None,
        stac_json: bool | PathLike | None = None,
    ) -> dict[str, Any]: ...
    def download_batch(
        self,
        tasks: Iterable[BatchTaskSpec],
        job_dir: PathLike | None = None,
        resume: bool = False,
        retry_only_retryable: bool = False,
        pack: PackFormatStr = "tif",
        overviews: bool = False,
        cog: bool = False,
        max_active_tasks: int = 16,
        max_ram_mb: int = 512,
        progress_cb: ProgressCallback | None = None,
    ) -> list[dict[str, Any]]: ...

    # Tier 2: Mid-Level API
    def resolve_tiles(
        self,
        aoi: AoiInput,
        zoom: int,
        date: DateInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        max_tiles: int | None = None,
        max_date_diff_days: int | None = None,
    ) -> list[TilePlanDict]: ...
    def fetch_tiles(
        self,
        plans: Iterable[Mapping[str, Any]],
        decode: bool = False,
    ) -> list[FetchedTileDict]: ...
    def read_array(
        self,
        aoi: AoiInput,
        zoom: int,
        date: DateInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        alpha: bool = False,
        clip_aoi: bool = False,
        max_tiles: int | None = None,
        resample_mode: ResampleModeStr = "nearest",
        max_date_diff_days: int | None = None,
        force_no_limit: bool = False,
        max_raster_mb: int | None = None,
        source: DownloadSourceStr = "google",
    ) -> tuple[NDArray[np.uint8], RasterMetaDict]: ...
    def render_xyz_tile(
        self,
        date: DateInput | None,
        z: int,
        x: int,
        y: int,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        max_date_diff_days: int | None = None,
        lock_zoom: int | None = None,
        zoom_offset: int = 0,
        default_fallback: bool | None = None,
        default_layer_only: bool = False,
        provider_include: Sequence[str] | None = None,
        provider_exclude: Sequence[str] | None = None,
        tile_size: int = 256,
        output_format: Literal["auto", "jpg", "jpeg", "png"] = "png",
        jpeg_quality: int = 88,
        source: DownloadSourceStr = "google",
    ) -> tuple[NDArray[np.uint8], bytes, XyzTileMetaDict]: ...
    def identify_point(
        self,
        lon: float,
        lat: float,
        zoom: int,
        date: DateInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 6,
        max_date_diff_days: int | None = None,
        lock_zoom: int | None = None,
        zoom_offset: int = 0,
        default_fallback: bool | None = None,
        default_layer_only: bool = False,
        provider_include: Sequence[str] | None = None,
        provider_exclude: Sequence[str] | None = None,
        source: DownloadSourceStr = "google",
    ) -> dict[str, Any]: ...
    def inspect_viewport(
        self,
        aoi: AoiInput,
        zoom: int,
        date: DateInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 6,
        max_date_diff_days: int | None = None,
        lock_zoom: int | None = None,
        zoom_offset: int = 0,
        default_fallback: bool | None = None,
        default_layer_only: bool = False,
        provider_include: Sequence[str] | None = None,
        provider_exclude: Sequence[str] | None = None,
        max_tiles: int | None = None,
        source: DownloadSourceStr = "google",
    ) -> dict[str, Any]: ...
    def render_point_patch(
        self,
        lon: float,
        lat: float,
        zoom: int,
        size: int = 256,
        date: DateInput | None = None,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 4,
        max_date_diff_days: int | None = None,
        lock_zoom: int | None = None,
        zoom_offset: int = 0,
        default_fallback: bool | None = None,
        default_layer_only: bool = False,
        provider_include: Sequence[str] | None = None,
        provider_exclude: Sequence[str] | None = None,
        output_format: Literal["auto", "jpg", "jpeg", "png"] = "auto",
        jpeg_quality: int = 88,
        source: DownloadSourceStr = "google",
    ) -> tuple[bytes, dict[str, Any]]: ...
    def dump_tiles(
        self,
        aoi: AoiInput,
        zoom: int,
        date: DateInput | None,
        out_dir: PathLike,
        match_policy: MatchPolicyStr = "on_or_before",
        fallback_levels: int = 0,
        max_tiles: int | None = None,
        write_manifest: bool = True,
        force_no_limit: bool = False,
        max_date_diff_days: int | None = None,
        format_template: str | None = None,
        progress_cb: ProgressCallback | None = None,
        source: DownloadSourceStr = "google",
    ) -> dict[str, Any]: ...
    def dbroot_info(self, force_refresh: bool = False) -> dict[str, Any]: ...
    def provider_copyright(self, provider_id: int) -> str | None: ...

    # Tier 3: Low-Level API
    def get_packet(self, prefix: str, epoch: int) -> QuadtreePacketDict: ...
    def fetch_raw_tile(
        self,
        path: str,
        epoch: int,
        date: DateInput | None = None,
        is_default_layer: bool = False,
    ) -> bytes: ...
    def metrics(self) -> dict[str, Any]: ...
    def cache_stats(self) -> dict[str, Any]: ...
    def cache_prune(self, max_bytes: int) -> dict[str, Any]: ...
    def cache_clear(self, scope: CacheClearScopeStr = "all") -> None: ...
    def flush(self) -> None: ...
