"""Industrial pipeline example: Catalog -> Filter -> Lossless Multi-Temporal GPKG Batch + Resume."""

from pathlib import Path

import gehi


def main() -> None:
    aoi_path = Path("plots.geojson")  # Also supports .shp, .gpkg, .kml, .kmz, .wkt
    out_dir = Path("out_gpkg")
    job_dir = Path("job_ledger")

    with gehi.Client(
        # proxy_file="proxies.txt",  # Optional multi-proxy pool (.txt / .json / .toml)
        cache_mode="meta",
    ) as client:
        # 1. Read & auto-reproject multi-feature vector to WGS84
        features = gehi.read_features(str(aoi_path), id_field="plot_id")
        print(f"Loaded {len(features)} features")

        # 2. Joint BFS catalog query + CSV & Year x Feature coverage matrix export
        catalog = client.query_catalog(
            features=features,
            zoom=18,
            date_from="2022-01-01",
            date_to="2025-12-31",
            out_csv="catalog.csv",
            out_matrix="matrix_year_feature.csv",
        )
        print(f"Cataloged {len(catalog['entries'])} feature-date records")

        # 3. Compile declarative selection rules (e.g., best coverage date per year)
        tasks = client.compile_selection(
            catalog,
            rules=[
                {
                    "kind": "yearly",
                    "from_year": 2022,
                    "to_year": 2025,
                    "pick": "best_coverage",
                    "min_coverage": 0.9,
                }
            ],
            features=features,
            out_dir=str(out_dir),
            max_tiles=10000,
        )

        # 4. Run flattened concurrent batch with lossless GeoPackage packing & resume ledger
        results = client.download_batch(
            tasks=tasks,
            pack="gpkg",
            job_dir=str(job_dir),
            resume=True,
        )
        ok = sum(1 for r in results if r.get("error") is None)
        print(
            f"Completed {ok}/{len(results)} multi-temporal GeoPackage outputs in {out_dir}"
        )


if __name__ == "__main__":
    main()
