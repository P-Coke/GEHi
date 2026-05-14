from __future__ import annotations

from ...config import AppConfig
from ...google_earth import GoogleEarthFastDownloader
from ...download.segment import LocalLandingSegmentWriter
from ...workspace import Workspace


class GoogleEarthProvider:
    def __init__(self, config: AppConfig, workspace: Workspace, *, proxy_slot_name: str, zoom: int, batch_id: int, worker_label: str) -> None:
        proxy_slot = config.proxies["primary"] if proxy_slot_name == "primary" else config.proxies["secondary"]
        segment_writer = LocalLandingSegmentWriter(
            root=workspace.paths.landing_segments_dir,
            zoom=zoom,
            batch_id=batch_id,
            worker_label=worker_label,
            max_records_per_segment=config.storage.segment_max_records,
            max_bytes_per_segment_mb=config.storage.segment_max_bytes_mb,
            flush_interval=config.storage.segment_flush_interval,
        )
        self._downloader = GoogleEarthFastDownloader(config, proxy_slot, segment_writer)

    def fetch_task(self, task: dict, *, progress_callback=None):
        bbox = task["bbox"]
        return self._downloader.prefetch_bbox_task_fast(
            sample_id=str(task["sample_id"]),
            imagery_date=str(task["imagery_date"]),
            zoom=int(task["target_zoom"]),
            min_lat=float(bbox["min_lat"]),
            min_lon=float(bbox["min_lon"]),
            max_lat=float(bbox["max_lat"]),
            max_lon=float(bbox["max_lon"]),
            progress_callback=progress_callback,
        )

    def close(self) -> None:
        self._downloader.segment_writer.close()
