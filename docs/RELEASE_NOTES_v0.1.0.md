# GEHI v0.1.0

## Summary

`gehi` is now packaged as a self-contained, Windows-first Python toolkit for historical Google Earth scan, download, archive, and export workflows.

This release removes the runtime dependency on the sibling `clean_pipeline` repository and ships the minimum Google Earth core required to run:

- `samples import`
- `scan run`
- `tasks build/split`
- `download start`
- `archive run`
- `export gpkg`
- `export tif`
- `export jpg`

## Highlights

- Self-contained `gehi` package with bundled protobuf descriptor assets
- File-based task backend with worker assignments, progress, done, failed, and event logs
- Formal tile packs plus local `catalog.sqlite` and `metadata.sqlite`
- Export support for:
  - GeoPackage
  - GeoTIFF
  - JPEG
- Configurable compression settings for `gpkg`, `tif`, and `jpg`
- GitHub Actions for build/test and release artifact generation

## Verified

- `python -m build` produces `sdist` and `wheel`
- Wheel installs into a clean virtual environment
- `gehi --help` runs after wheel install
- Unit and smoke tests pass
- Real Windows smoke validation completed for:
  - direct sample import
  - direct scan
  - direct z18 download
  - archive to formal catalog
  - `tif` and `jpg` export

## Known limitations

- Windows-first only
- CI does not perform real Google Earth network access
- Export runtime depends on a working Windows GIS stack, especially `numpy` and `rasterio`
- The current fast path relies primarily on in-process cache; durable metadata cache reuse is a follow-up optimization

## Artifacts

- Source distribution: `dist/gehi-0.1.0.tar.gz`
- Wheel: `dist/gehi-0.1.0-py3-none-any.whl`

## GitHub Release

When creating the GitHub Release for tag `v0.1.0`:

- use this document as the release body
- upload both files from `dist/`
- keep the release title as `GEHI v0.1.0`
