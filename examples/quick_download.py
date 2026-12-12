"""Minimal example: query historical dates and download a zero-reencode GeoTIFF."""

from pathlib import Path

import gehi


def main() -> None:
    bbox = (116.385, 39.900, 116.400, 39.915)  # Central Beijing
    with gehi.Client(
        # proxies=["http://127.0.0.1:10808"],  # Optional; uses system proxy by default
        cache_mode="meta",  # Default: caches metadata only (no tiles.sqlite)
    ) as client:
        # 1. Query historical imagery dates across both Google Earth and Esri Wayback
        avail = client.query_availability(
            aoi=bbox,
            zoom=17,
            source="all",
            date_from="2020-01-01",
        )
        google_dates = avail["google"]["dates"]
        wayback_dates = avail["wayback"]["dates"]
        print(
            f"Found {len(google_dates)} Google Earth dates and "
            f"{len(wayback_dates)} Esri Wayback releases:"
        )
        for item in google_dates[:5]:
            print(
                f"  [google]  {item['date']}  coverage={item['coverage_ratio']:.1%}"
            )
        for item in wayback_dates[:5]:
            print(
                f"  [wayback] {item['date']}  release={item['release_num']}"
            )

        # 2. Download a zero-reencode tiled GeoTIFF (default: compression="jpeg_passthrough")
        out_path = Path("scene_z17.tif")
        report = client.download_geotiff(
            aoi=bbox,
            zoom=17,
            date="2024-12-07",
            out_path=str(out_path),
            provenance_json=True,
            overwrite=True,
        )
        print(
            f"Saved {report['out_path']} ({report['width']}x{report['height']}, "
            f"{report['bytes_written'] / 1024 / 1024:.2f} MiB, "
            f"{report['elapsed_ms']} ms)"
        )


if __name__ == "__main__":
    main()
