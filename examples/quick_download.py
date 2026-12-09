"""Minimal example: query historical dates and download a zero-reencode GeoTIFF."""

from pathlib import Path
import gehi


def main() -> None:
    bbox = (116.385, 39.900, 116.400, 39.915)  # Central Beijing
    client = gehi.Client(
        # proxies=["http://127.0.0.1:10808"],  # Optional; uses system proxy by default
        cache_mode="meta",  # Default: caches metadata only (no tiles.sqlite)
    )

    # 1. Query historical imagery dates across both Google Earth and Esri Wayback
    dates = client.query_availability(
        bbox=bbox,
        zoom=17,
        source="all",
        date_from="2020-01-01",
    )
    print(f"Found {len(dates)} historical records:")
    for item in dates[:5]:
        print(f"  {item.date}  source={item.source}  coverage={item.coverage:.1%}")

    # 2. Download a zero-reencode tiled GeoTIFF (default: compression="jpeg_passthrough")
    out_path = Path("scene_z17.tif")
    report = client.download_geotiff(
        bbox=bbox,
        zoom=17,
        out_path=str(out_path),
        date="2024-12-07",
        provenance=True,
        overwrite=True,
    )
    print(
        f"Saved {report.path} ({report.width}x{report.height}, "
        f"{report.bytes_written / 1024 / 1024:.2f} MiB, "
        f"{report.elapsed_ms} ms)"
    )


if __name__ == "__main__":
    main()
