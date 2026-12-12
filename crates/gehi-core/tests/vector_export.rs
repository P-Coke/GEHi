use gehi_core::export::{
    CogBackend, CogOptions, GpkgRasterWriter, GpkgTileCrs, MbtilesOptions, MbtilesWriter,
    build_cog_or_overviews, keyhole_row_to_gpkg_row, xyz_y_to_tms_y,
};
use gehi_core::raster::{
    BigTiffMode, Compression, GeoTiffWriterOptions, RasterGridSpec, RgbTile,
    StreamingGeoTiffWriter, TILE_SIZE,
};
use gehi_core::tile::{BBox, KeyholeTile};
use gehi_core::vector::read_features;
use rusqlite::{Connection, params};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const WEB_MERCATOR_RADIUS_M: f64 = 6_378_137.0;

fn lon_lat_to_3857(lon: f64, lat: f64) -> (f64, f64) {
    let x = lon.to_radians() * WEB_MERCATOR_RADIUS_M;
    let y =
        ((std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0).tan()).ln() * WEB_MERCATOR_RADIUS_M;
    (x, y)
}

fn find_test_gdal_tool(exe_name: &str) -> Option<PathBuf> {
    gehi_core::gdal::discover_tool(None, exe_name, None, None)
}

fn run_gdalinfo_json(gdalinfo: &Path, target: &str, with_stats: bool) -> serde_json::Value {
    let mut cmd = Command::new(gdalinfo);
    cmd.arg("-json");
    if with_stats {
        cmd.arg("-stats");
    }
    cmd.arg(target);
    let out = cmd.output().expect("failed to execute gdalinfo");
    assert!(
        out.status.success(),
        "gdalinfo failed for '{target}': {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("gdalinfo output was not valid JSON")
}

/// Generates a valid 256x256 RGB PNG tile with a deterministic non-zero color pattern.
fn make_synthetic_png_tile(r_base: u8, g_base: u8, b_base: u8) -> Vec<u8> {
    let mut rgb = vec![0u8; TILE_SIZE * TILE_SIZE * 3];
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let idx = (y * TILE_SIZE + x) * 3;
            rgb[idx] = r_base.wrapping_add((x % 32) as u8);
            rgb[idx + 1] = g_base.wrapping_add((y % 32) as u8);
            rgb[idx + 2] = b_base;
        }
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, TILE_SIZE as u32, TILE_SIZE as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&rgb).expect("png body");
    }
    out
}

fn assert_bbox_approx(actual: BBox, expected: (f64, f64, f64, f64), tol: f64) {
    assert!(
        (actual.west - expected.0).abs() <= tol
            && (actual.south - expected.1).abs() <= tol
            && (actual.east - expected.2).abs() <= tol
            && (actual.north - expected.3).abs() <= tol,
        "bbox mismatch: actual={actual:?}, expected={expected:?}, tol={tol}"
    );
}

#[test]
fn test_read_geojson_and_wkt_features() {
    let tmp = TempDir::new().unwrap();

    // Multi-feature GeoJSON
    let geojson_path = tmp.path().join("sites.geojson");
    let geojson_str = r#"{
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "id": "gj-1",
                "properties": { "sample_id": "S_001", "region": "north" },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[116.30, 39.90], [116.32, 39.90], [116.32, 39.92], [116.30, 39.92], [116.30, 39.90]]]
                }
            },
            {
                "type": "Feature",
                "properties": { "sample_id": "S_002", "region": "south" },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[[121.40, 31.20], [121.42, 31.20], [121.42, 31.22], [121.40, 31.22], [121.40, 31.20]]]
                }
            }
        ]
    }"#;
    std::fs::write(&geojson_path, geojson_str).unwrap();

    let feats_custom = read_features(&geojson_path, Some("sample_id")).unwrap();
    assert_eq!(feats_custom.len(), 2);
    assert_eq!(feats_custom[0].id, "S_001");
    assert_eq!(feats_custom[1].id, "S_002");
    assert_eq!(
        feats_custom[0]
            .properties
            .get("region")
            .and_then(|v| v.as_str()),
        Some("north")
    );
    assert_bbox_approx(
        feats_custom[0].aoi.bounds(),
        (116.30, 39.90, 116.32, 39.92),
        1e-6,
    );
    assert_bbox_approx(
        feats_custom[1].aoi.bounds(),
        (121.40, 31.20, 121.42, 31.22),
        1e-6,
    );

    // Default ID resolution (feature.id -> properties["sample_id"])
    let feats_default = read_features(&geojson_path, None).unwrap();
    assert_eq!(feats_default[0].id, "gj-1");
    assert_eq!(feats_default[1].id, "S_002");

    // WKT GeometryCollection splitting
    let wkt_path = tmp.path().join("sites.wkt");
    let wkt_str = "GEOMETRYCOLLECTION(POLYGON((116.30 39.90, 116.31 39.90, 116.31 39.91, 116.30 39.91, 116.30 39.90)), POLYGON((121.40 31.20, 121.41 31.20, 121.41 31.21, 121.40 31.21, 121.40 31.20)))";
    std::fs::write(&wkt_path, wkt_str).unwrap();

    let wkt_feats = read_features(&wkt_path, None).unwrap();
    assert_eq!(wkt_feats.len(), 2);
    assert_eq!(wkt_feats[0].id, "feature_0000");
    assert_eq!(wkt_feats[1].id, "feature_0001");
    assert_bbox_approx(
        wkt_feats[0].aoi.bounds(),
        (116.30, 39.90, 116.31, 39.91),
        1e-6,
    );
}

#[test]
fn test_read_kml_and_kmz_features() {
    let tmp = TempDir::new().unwrap();
    let kml_xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
  <Document>
    <Placemark>
      <name>Beijing_Plot</name>
      <ExtendedData>
        <Data name="site_code"><value>BJ-01</value></Data>
        <Data name="crop"><value>wheat</value></Data>
      </ExtendedData>
      <Polygon>
        <outerBoundaryIs>
          <LinearRing>
            <coordinates>116.30,39.90,0 116.35,39.90,0 116.35,39.95,0 116.30,39.95,0 116.30,39.90,0</coordinates>
          </LinearRing>
        </outerBoundaryIs>
      </Polygon>
    </Placemark>
    <Placemark>
      <name>Multi_Plot</name>
      <ExtendedData>
        <SchemaData schemaUrl="#s1">
          <SimpleData name="site_code">SH-02</SimpleData>
        </SchemaData>
      </ExtendedData>
      <MultiGeometry>
        <Polygon>
          <outerBoundaryIs>
            <LinearRing>
              <coordinates>121.40,31.20 121.41,31.20 121.41,31.21 121.40,31.21 121.40,31.20</coordinates>
            </LinearRing>
          </outerBoundaryIs>
        </Polygon>
        <Polygon>
          <outerBoundaryIs>
            <LinearRing>
              <coordinates>121.42,31.22 121.43,31.22 121.43,31.23 121.42,31.23 121.42,31.22</coordinates>
            </LinearRing>
          </outerBoundaryIs>
        </Polygon>
      </MultiGeometry>
    </Placemark>
  </Document>
</kml>"##;

    let kml_path = tmp.path().join("plots.kml");
    std::fs::write(&kml_path, kml_xml).unwrap();

    let kml_feats = read_features(&kml_path, Some("site_code")).unwrap();
    assert_eq!(kml_feats.len(), 2);
    assert_eq!(kml_feats[0].id, "BJ-01");
    assert_eq!(kml_feats[1].id, "SH-02");
    assert_eq!(
        kml_feats[0].properties.get("crop").and_then(|v| v.as_str()),
        Some("wheat")
    );
    assert_bbox_approx(
        kml_feats[0].aoi.bounds(),
        (116.30, 39.90, 116.35, 39.95),
        1e-6,
    );
    assert_bbox_approx(
        kml_feats[1].aoi.bounds(),
        (121.40, 31.20, 121.43, 31.23),
        1e-6,
    );

    // Pack the same KML inside a KMZ ZIP archive
    let kmz_path = tmp.path().join("plots.kmz");
    {
        let file = File::create(&kmz_path).unwrap();
        let mut zip_writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip_writer.start_file("doc.kml", options).unwrap();
        zip_writer.write_all(kml_xml.as_bytes()).unwrap();
        zip_writer.finish().unwrap();
    }

    let kmz_feats = read_features(&kmz_path, None).unwrap();
    assert_eq!(kmz_feats.len(), 2);
    assert_eq!(kmz_feats[0].id, "Beijing_Plot");
    assert_eq!(kmz_feats[1].id, "Multi_Plot");
    assert_bbox_approx(
        kmz_feats[0].aoi.bounds(),
        (116.30, 39.90, 116.35, 39.95),
        1e-6,
    );
}

fn write_test_shapefile(path: &Path, is_3857: bool) {
    use shapefile::dbase::{FieldName, FieldValue, Record, TableWriterBuilder};
    use shapefile::{Point, Polygon, PolygonRing, Writer};

    let table_builder = TableWriterBuilder::new()
        .add_character_field(FieldName::try_from("sample_id").unwrap(), 16)
        .add_numeric_field(FieldName::try_from("area_ha").unwrap(), 10, 2);

    let mut writer = Writer::from_path(path, table_builder).unwrap();

    let boxes_wgs84 = [
        ("SHP_01", 12.5, (116.30, 39.90, 116.32, 39.92)),
        ("SHP_02", 24.0, (121.40, 31.20, 121.42, 31.22)),
    ];

    for (id, area, (w, s, e, n)) in boxes_wgs84 {
        let corners = [(w, s), (w, n), (e, n), (e, s), (w, s)];
        let pts: Vec<Point> = corners
            .into_iter()
            .map(|(lon, lat)| {
                if is_3857 {
                    let (x, y) = lon_lat_to_3857(lon, lat);
                    Point::new(x, y)
                } else {
                    Point::new(lon, lat)
                }
            })
            .collect();
        let poly = Polygon::new(PolygonRing::Outer(pts));
        let mut rec = Record::default();
        rec.insert(
            "sample_id".to_string(),
            FieldValue::Character(Some(id.to_string())),
        );
        rec.insert("area_ha".to_string(), FieldValue::Numeric(Some(area)));
        writer.write_shape_and_record(&poly, &rec).unwrap();
    }
    drop(writer);

    let prj_wkt = if is_3857 {
        r#"PROJCS["WGS_1984_Web_Mercator_Auxiliary_Sphere",GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],PROJECTION["Mercator_Auxiliary_Sphere"],PARAMETER["False_Easting",0.0],PARAMETER["False_Northing",0.0],PARAMETER["Central_Meridian",0.0],PARAMETER["Standard_Parallel_1",0.0],PARAMETER["Auxiliary_Sphere_Type",0.0],UNIT["Meter",1.0],AUTHORITY["EPSG",3857]]"#
    } else {
        r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433],AUTHORITY["EPSG",4326]]"#
    };
    std::fs::write(path.with_extension("prj"), prj_wkt).unwrap();
}

#[test]
fn test_read_shapefile_wgs84_and_3857() {
    let tmp = TempDir::new().unwrap();

    // WGS84 Shapefile
    let shp_4326 = tmp.path().join("sites_4326.shp");
    write_test_shapefile(&shp_4326, false);
    let feats_4326 = read_features(&shp_4326, Some("sample_id")).unwrap();
    assert_eq!(feats_4326.len(), 2);
    assert_eq!(feats_4326[0].id, "SHP_01");
    assert_eq!(feats_4326[1].id, "SHP_02");
    assert_bbox_approx(
        feats_4326[0].aoi.bounds(),
        (116.30, 39.90, 116.32, 39.92),
        1e-6,
    );
    assert_bbox_approx(
        feats_4326[1].aoi.bounds(),
        (121.40, 31.20, 121.42, 31.22),
        1e-6,
    );

    // EPSG:3857 Shapefile -> pure-Rust analytical reprojection to WGS84
    let shp_3857 = tmp.path().join("sites_3857.shp");
    write_test_shapefile(&shp_3857, true);
    let feats_3857 = read_features(&shp_3857, None).unwrap();
    assert_eq!(feats_3857.len(), 2);
    assert_eq!(feats_3857[0].id, "SHP_01");
    assert_eq!(feats_3857[1].id, "SHP_02");
    assert_bbox_approx(
        feats_3857[0].aoi.bounds(),
        (116.30, 39.90, 116.32, 39.92),
        1e-5,
    );
    assert_bbox_approx(
        feats_3857[1].aoi.bounds(),
        (121.40, 31.20, 121.42, 31.22),
        1e-5,
    );
}

fn encode_gpkg_polygon_blob(srs_id: i32, coords: &[(f64, f64)]) -> Vec<u8> {
    let mut blob = Vec::new();
    // GP header: magic "GP", version 0, flags = 0x01 (little endian, no envelope)
    blob.extend_from_slice(b"GP");
    blob.push(0);
    blob.push(0x01);
    blob.extend_from_slice(&srs_id.to_le_bytes());

    // ISO WKB Polygon (2D, little endian)
    blob.push(1); // little endian
    blob.extend_from_slice(&3u32.to_le_bytes()); // Polygon
    blob.extend_from_slice(&1u32.to_le_bytes()); // 1 ring
    blob.extend_from_slice(&(coords.len() as u32).to_le_bytes());
    for &(x, y) in coords {
        blob.extend_from_slice(&x.to_le_bytes());
        blob.extend_from_slice(&y.to_le_bytes());
    }
    blob
}

fn write_test_vector_gpkg(path: &Path, srs_id: i32) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE gpkg_spatial_ref_sys (
            srs_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL PRIMARY KEY,
            organization TEXT NOT NULL,
            organization_coordsys_id INTEGER NOT NULL,
            definition TEXT NOT NULL,
            description TEXT
        );
        CREATE TABLE gpkg_contents (
            table_name TEXT NOT NULL PRIMARY KEY,
            data_type TEXT NOT NULL,
            identifier TEXT UNIQUE,
            description TEXT DEFAULT '',
            last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE,
            srs_id INTEGER
        );
        CREATE TABLE gpkg_geometry_columns (
            table_name TEXT NOT NULL,
            column_name TEXT NOT NULL,
            geometry_type_name TEXT NOT NULL,
            srs_id INTEGER NOT NULL,
            z TINYINT NOT NULL,
            m TINYINT NOT NULL
        );
        CREATE TABLE parcels (
            fid INTEGER PRIMARY KEY AUTOINCREMENT,
            sample_id TEXT NOT NULL,
            label TEXT NOT NULL,
            geom BLOB NOT NULL
        );",
    )
    .unwrap();

    conn.execute(
        "INSERT INTO gpkg_spatial_ref_sys VALUES (?1, ?2, 'EPSG', ?2, 'undefined', '')",
        params![format!("EPSG:{srs_id}"), srs_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gpkg_contents (table_name, data_type, identifier, srs_id) VALUES ('parcels', 'features', 'parcels', ?1)",
        params![srs_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gpkg_geometry_columns VALUES ('parcels', 'geom', 'POLYGON', ?1, 0, 0)",
        params![srs_id],
    )
    .unwrap();

    let boxes = [
        ("GPKG_01", "forest", (116.30, 39.90, 116.32, 39.92)),
        ("GPKG_02", "urban", (121.40, 31.20, 121.42, 31.22)),
    ];

    for (sid, label, (w, s, e, n)) in boxes {
        let ring: Vec<(f64, f64)> = [(w, s), (e, s), (e, n), (w, n), (w, s)]
            .into_iter()
            .map(|(lon, lat)| {
                if srs_id == 3857 {
                    lon_lat_to_3857(lon, lat)
                } else {
                    (lon, lat)
                }
            })
            .collect();
        let blob = encode_gpkg_polygon_blob(srs_id, &ring);
        conn.execute(
            "INSERT INTO parcels (sample_id, label, geom) VALUES (?1, ?2, ?3)",
            params![sid, label, blob],
        )
        .unwrap();
    }
}

#[test]
fn test_read_gpkg_vector_4326_and_3857() {
    let tmp = TempDir::new().unwrap();

    let gpkg_4326 = tmp.path().join("parcels_4326.gpkg");
    write_test_vector_gpkg(&gpkg_4326, 4326);
    let feats_4326 = read_features(&gpkg_4326, Some("sample_id")).unwrap();
    assert_eq!(feats_4326.len(), 2);
    assert_eq!(feats_4326[0].id, "GPKG_01");
    assert_eq!(feats_4326[1].id, "GPKG_02");
    assert_eq!(
        feats_4326[0]
            .properties
            .get("label")
            .and_then(|v| v.as_str()),
        Some("forest")
    );
    assert_bbox_approx(
        feats_4326[0].aoi.bounds(),
        (116.30, 39.90, 116.32, 39.92),
        1e-6,
    );

    let gpkg_3857 = tmp.path().join("parcels_3857.gpkg");
    write_test_vector_gpkg(&gpkg_3857, 3857);
    let feats_3857 = read_features(&gpkg_3857, Some("sample_id")).unwrap();
    assert_eq!(feats_3857.len(), 2);
    assert_eq!(feats_3857[0].id, "GPKG_01");
    assert_eq!(feats_3857[1].id, "GPKG_02");
    assert_bbox_approx(
        feats_3857[0].aoi.bounds(),
        (116.30, 39.90, 116.32, 39.92),
        1e-5,
    );
    assert_bbox_approx(
        feats_3857[1].aoi.bounds(),
        (121.40, 31.20, 121.42, 31.22),
        1e-5,
    );
}

#[test]
fn test_lossless_multitemporal_gpkg_and_mbtiles_with_gdalinfo() {
    let tmp = TempDir::new().unwrap();
    let tile_a = make_synthetic_png_tile(40, 120, 200);
    let tile_b = make_synthetic_png_tile(180, 60, 90);

    // 1. Multi-temporal GeoPackage (2 historical dates in 1 .gpkg file: EPSG:4326 Keyhole + EPSG:3857 Wayback)
    let gpkg_path = tmp.path().join("multitemporal.gpkg");
    let zoom: u8 = 10;
    let col: u32 = 843;
    let kh_row: u32 = 625;
    let gpkg_row = keyhole_row_to_gpkg_row(zoom, kh_row).unwrap();
    assert_eq!(gpkg_row, ((1u32 << zoom) - 1) - kh_row);

    let mut gpkg = GpkgRasterWriter::create(&gpkg_path, true).unwrap();
    let l1 = gpkg
        .add_layer(
            "date_2020_05_01",
            GpkgTileCrs::Epsg4326Keyhole,
            zoom,
            &[
                (col, gpkg_row, tile_a.as_slice()),
                (col + 1, gpkg_row, tile_a.as_slice()),
            ],
        )
        .unwrap();
    assert_eq!(l1.tiles_written, 2);

    let l2 = gpkg
        .add_layer(
            "wayback_2023_08_15",
            GpkgTileCrs::Epsg3857WebMercator,
            zoom,
            &[(843, 388, tile_b.as_slice()), (844, 388, tile_b.as_slice())],
        )
        .unwrap();
    assert_eq!(l2.tiles_written, 2);

    let report = gpkg.finish().unwrap();
    assert_eq!(report.layers.len(), 2);
    assert_eq!(report.total_tiles, 4);
    assert!(report.bytes_written > 0);

    // Verify 100% lossless byte-for-byte BLOB storage
    {
        let conn = Connection::open(&gpkg_path).unwrap();
        let stored_a: Vec<u8> = conn
            .query_row(
                "SELECT tile_data FROM date_2020_05_01 WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                params![i64::from(zoom), i64::from(col), i64::from(gpkg_row)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stored_a, tile_a,
            "GPKG must store raw tile bytes losslessly"
        );
    }

    // 2. MBTiles 1.3 with TMS Y-flip
    let mbtiles_path = tmp.path().join("wayback.mbtiles");
    let xyz_y: u32 = 388;
    let expected_tms_y = xyz_y_to_tms_y(zoom, xyz_y).unwrap();
    assert_eq!(expected_tms_y, ((1u32 << zoom) - 1) - xyz_y);

    let mut mbt = MbtilesWriter::create(
        &mbtiles_path,
        MbtilesOptions {
            name: "test_wayback".to_string(),
            format: None,
            description: Some("synthetic mbtiles".to_string()),
            overwrite: true,
        },
    )
    .unwrap();
    mbt.add_tiles(
        zoom,
        &[
            (843, xyz_y, tile_b.as_slice()),
            (844, xyz_y, tile_b.as_slice()),
        ],
    )
    .unwrap();
    let mbt_report = mbt.finish().unwrap();
    assert_eq!(mbt_report.format, "png");
    assert_eq!(mbt_report.minzoom, zoom);
    assert_eq!(mbt_report.maxzoom, zoom);
    assert_eq!(mbt_report.total_tiles, 2);

    // Verify with gdalinfo.exe if installed
    if let Some(gdalinfo) = find_test_gdal_tool(if cfg!(windows) {
        "gdalinfo.exe"
    } else {
        "gdalinfo"
    }) {
        // Multi-subdataset GeoPackage check
        let root_info = run_gdalinfo_json(&gdalinfo, gpkg_path.to_str().unwrap(), false);
        let subdatasets = root_info["metadata"]["SUBDATASETS"]
            .as_object()
            .expect("multi-layer GPKG must expose SUBDATASETS in gdalinfo");
        assert!(
            subdatasets.len() >= 4,
            "expected 2 subdatasets (4 keys: NAME+DESC each), got {subdatasets:?}"
        );

        let sub1 = format!("GPKG:{}:date_2020_05_01", gpkg_path.display());
        let info1 = run_gdalinfo_json(&gdalinfo, &sub1, true);
        let wkt1 = info1["coordinateSystem"]["wkt"].as_str().unwrap_or("");
        assert!(
            wkt1.contains("4326") || wkt1.contains("WGS 84"),
            "subdataset 1 CRS mismatch: {wkt1}"
        );
        let mean1 = info1["bands"][0]["mean"].as_f64().unwrap_or(0.0);
        assert!(
            mean1 > 0.0,
            "subdataset 1 pixel stats should be non-zero, got {mean1}"
        );

        let sub2 = format!("GPKG:{}:wayback_2023_08_15", gpkg_path.display());
        let info2 = run_gdalinfo_json(&gdalinfo, &sub2, true);
        let wkt2 = info2["coordinateSystem"]["wkt"].as_str().unwrap_or("");
        assert!(
            wkt2.contains("3857") || wkt2.contains("Mercator"),
            "subdataset 2 CRS mismatch: {wkt2}"
        );
        let mean2 = info2["bands"][0]["mean"].as_f64().unwrap_or(0.0);
        assert!(
            mean2 > 0.0,
            "subdataset 2 pixel stats should be non-zero, got {mean2}"
        );

        // MBTiles check
        let mbt_info = run_gdalinfo_json(&gdalinfo, mbtiles_path.to_str().unwrap(), true);
        let mbt_wkt = mbt_info["coordinateSystem"]["wkt"].as_str().unwrap_or("");
        assert!(
            mbt_wkt.contains("3857") || mbt_wkt.contains("Mercator"),
            "MBTiles CRS mismatch: {mbt_wkt}"
        );
        let mbt_mean = mbt_info["bands"][0]["mean"].as_f64().unwrap_or(0.0);
        assert!(
            mbt_mean > 0.0,
            "MBTiles pixel stats should be non-zero, got {mbt_mean}"
        );
    }
}

#[test]
fn test_cog_and_pure_rust_overviews() {
    let tmp = TempDir::new().unwrap();
    let src_tif = tmp.path().join("source.tif");

    // Build a 512x512 EPSG:4326 tiled GeoTIFF (2x2 Keyhole tiles at z12)
    let zoom: u8 = 12;
    let base_tile = KeyholeTile::from_lon_lat(116.39, 39.91, zoom).unwrap();
    let tiles = [
        KeyholeTile::from_row_col(base_tile.row, base_tile.col, zoom).unwrap(),
        KeyholeTile::from_row_col(base_tile.row, base_tile.col + 1, zoom).unwrap(),
        KeyholeTile::from_row_col(base_tile.row + 1, base_tile.col, zoom).unwrap(),
        KeyholeTile::from_row_col(base_tile.row + 1, base_tile.col + 1, zoom).unwrap(),
    ];
    let b0 = tiles[0].bounds();
    let b3 = tiles[3].bounds();
    let bbox = BBox::new(b0.west, b0.south, b3.east, b3.north).unwrap();
    let grid = RasterGridSpec::from_bbox(&bbox, zoom).unwrap();
    assert_eq!(grid.width, 512);
    assert_eq!(grid.height, 512);

    let mut writer = StreamingGeoTiffWriter::create(
        &src_tif,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Deflate,
            alpha: false,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
        },
    )
    .unwrap();

    let mut rgb = vec![0u8; TILE_SIZE * TILE_SIZE * 3];
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let i = (y * TILE_SIZE + x) * 3;
            rgb[i] = 60 + (x % 64) as u8;
            rgb[i + 1] = 110 + (y % 64) as u8;
            rgb[i + 2] = 170;
        }
    }
    let tile_data: Vec<(KeyholeTile, RgbTile)> = tiles
        .iter()
        .cloned()
        .map(|t| (t, RgbTile { data: rgb.clone() }))
        .collect();

    for stripe_row in 0..grid.tiles_down() {
        let refs: Vec<(KeyholeTile, &RgbTile)> =
            tile_data.iter().map(|(t, r)| (t.clone(), r)).collect();
        writer
            .write_stripe_from_tiles(stripe_row, &refs, None)
            .unwrap();
    }
    writer.finish().unwrap();

    // 1. Test pure-Rust tiled multi-level overview fallback
    let pure_dst = tmp.path().join("pure_rust_overviews.tif");
    let pure_report = build_cog_or_overviews(
        &src_tif,
        &pure_dst,
        &CogOptions {
            compression: Compression::Deflate,
            overview_levels: vec![2, 4],
            block_size: 256,
            overwrite: true,
            force_pure_rust: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(pure_report.backend, CogBackend::PureRustTiledOverviews);
    assert_eq!(pure_report.overview_levels, vec![2, 4]);
    assert!(pure_report.bytes_written > 0);

    // 2. Test GDAL COG backend when gdal_translate is available
    let gdal_translate = find_test_gdal_tool(if cfg!(windows) {
        "gdal_translate.exe"
    } else {
        "gdal_translate"
    });
    let gdal_cog_dst = tmp.path().join("gdal_cog.tif");
    if let Some(gt_bin) = &gdal_translate {
        let cog_report = build_cog_or_overviews(
            &src_tif,
            &gdal_cog_dst,
            &CogOptions {
                compression: Compression::Deflate,
                block_size: 256,
                overwrite: true,
                gdal_translate_bin: Some(gt_bin.clone()),
                force_pure_rust: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cog_report.backend, CogBackend::GdalCog);
        assert!(cog_report.bytes_written > 0);
    }

    // Verify overview levels & CRS via gdalinfo -json
    if let Some(gdalinfo) = find_test_gdal_tool(if cfg!(windows) {
        "gdalinfo.exe"
    } else {
        "gdalinfo"
    }) {
        let pure_info = run_gdalinfo_json(&gdalinfo, pure_dst.to_str().unwrap(), true);
        let pure_wkt = pure_info["coordinateSystem"]["wkt"].as_str().unwrap_or("");
        assert!(
            pure_wkt.contains("4326") || pure_wkt.contains("WGS 84"),
            "pure-Rust overview CRS mismatch: {pure_wkt}"
        );
        let overviews = pure_info["bands"][0]["overviews"]
            .as_array()
            .expect("pure-Rust overview TIFF must report overviews in gdalinfo -json");
        assert_eq!(
            overviews.len(),
            2,
            "expected 2 overview levels (1/2 and 1/4), got {overviews:?}"
        );

        if gdal_translate.is_some() {
            let cog_info = run_gdalinfo_json(&gdalinfo, gdal_cog_dst.to_str().unwrap(), true);
            let cog_wkt = cog_info["coordinateSystem"]["wkt"].as_str().unwrap_or("");
            assert!(
                cog_wkt.contains("4326") || cog_wkt.contains("WGS 84"),
                "GDAL COG CRS mismatch: {cog_wkt}"
            );
            let cog_overviews = cog_info["bands"][0]["overviews"]
                .as_array()
                .expect("GDAL COG must report overviews in gdalinfo -json");
            assert!(
                !cog_overviews.is_empty(),
                "GDAL COG should have >=1 overview level"
            );
        }
    }
}

fn list_dir_filenames(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn test_gpkg_and_mbtiles_atomic_no_sidecars_and_drop_cleanup() {
    let tile = make_synthetic_png_tile(70, 140, 210);
    let zoom: u8 = 10;
    let gpkg_row = keyhole_row_to_gpkg_row(zoom, 625).unwrap();

    // 1. GpkgRasterWriter success: zero -wal, -shm, or .tmp sidecars, and 8192-byte page_size.
    {
        let tmp = TempDir::new().unwrap();
        let gpkg_path = tmp.path().join("clean.gpkg");
        let mut writer = GpkgRasterWriter::create(&gpkg_path, false).unwrap();
        writer
            .add_layer(
                "layer_a",
                GpkgTileCrs::Epsg4326Keyhole,
                zoom,
                &[(843, gpkg_row, tile.as_slice())],
            )
            .unwrap();
        // Before finish(), target file must not exist yet (atomic temp-file build).
        assert!(
            !gpkg_path.exists(),
            "target .gpkg must not exist before finish()"
        );
        let report = writer.finish().unwrap();
        assert_eq!(report.total_tiles, 1);

        let files = list_dir_filenames(tmp.path());
        assert_eq!(
            files,
            vec!["clean.gpkg".to_string()],
            "GpkgRasterWriter must leave zero -wal, -shm, or .tmp files: {files:?}"
        );

        let conn = Connection::open(&gpkg_path).unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(page_size, 8192, "GPKG page_size should be 8192");

        // overwrite=false must fail upfront without touching the existing file.
        assert!(GpkgRasterWriter::create(&gpkg_path, false).is_err());
        assert_eq!(
            list_dir_filenames(tmp.path()),
            vec!["clean.gpkg".to_string()]
        );
    }

    // 2. GpkgRasterWriter dropped without finish(): zero target or .tmp files left behind.
    {
        let tmp = TempDir::new().unwrap();
        let gpkg_path = tmp.path().join("aborted.gpkg");
        {
            let mut writer = GpkgRasterWriter::create(&gpkg_path, false).unwrap();
            writer
                .add_layer(
                    "layer_a",
                    GpkgTileCrs::Epsg4326Keyhole,
                    zoom,
                    &[(843, gpkg_row, tile.as_slice())],
                )
                .unwrap();
            // Drop without calling finish()!
        }
        assert!(
            !gpkg_path.exists(),
            "dropped GpkgRasterWriter must not create target file"
        );
        let files = list_dir_filenames(tmp.path());
        assert!(
            files.is_empty(),
            "dropped GpkgRasterWriter must leave zero temp/sidecar files, found: {files:?}"
        );

        // Existing target with overwrite=true must remain intact if dropped without finish().
        std::fs::write(&gpkg_path, b"original-sentinel").unwrap();
        {
            let mut writer = GpkgRasterWriter::create(&gpkg_path, true).unwrap();
            writer
                .add_layer(
                    "layer_a",
                    GpkgTileCrs::Epsg4326Keyhole,
                    zoom,
                    &[(843, gpkg_row, tile.as_slice())],
                )
                .unwrap();
        }
        assert_eq!(
            std::fs::read(&gpkg_path).unwrap(),
            b"original-sentinel",
            "dropped GpkgRasterWriter(overwrite=true) must not clobber pre-existing target"
        );
        assert_eq!(
            list_dir_filenames(tmp.path()),
            vec!["aborted.gpkg".to_string()]
        );
    }

    // 3. MbtilesWriter success: zero -wal, -shm, or .tmp sidecars, and 8192-byte page_size.
    {
        let tmp = TempDir::new().unwrap();
        let mbt_path = tmp.path().join("clean.mbtiles");
        let mut writer = MbtilesWriter::create(
            &mbt_path,
            MbtilesOptions {
                name: "clean".to_string(),
                format: None,
                description: None,
                overwrite: false,
            },
        )
        .unwrap();
        writer
            .add_tiles(zoom, &[(843, 388, tile.as_slice())])
            .unwrap();
        assert!(
            !mbt_path.exists(),
            "target .mbtiles must not exist before finish()"
        );
        let report = writer.finish().unwrap();
        assert_eq!(report.total_tiles, 1);

        let files = list_dir_filenames(tmp.path());
        assert_eq!(
            files,
            vec!["clean.mbtiles".to_string()],
            "MbtilesWriter must leave zero -wal, -shm, or .tmp files: {files:?}"
        );

        let conn = Connection::open(&mbt_path).unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(page_size, 8192, "MBTiles page_size should be 8192");

        // overwrite=false must fail upfront without touching the existing file.
        assert!(
            MbtilesWriter::create(
                &mbt_path,
                MbtilesOptions {
                    overwrite: false,
                    ..MbtilesOptions::default()
                },
            )
            .is_err()
        );
        assert_eq!(
            list_dir_filenames(tmp.path()),
            vec!["clean.mbtiles".to_string()]
        );
    }

    // 4. MbtilesWriter dropped without finish(): zero target or .tmp files left behind.
    {
        let tmp = TempDir::new().unwrap();
        let mbt_path = tmp.path().join("aborted.mbtiles");
        {
            let mut writer = MbtilesWriter::create(
                &mbt_path,
                MbtilesOptions {
                    overwrite: false,
                    ..MbtilesOptions::default()
                },
            )
            .unwrap();
            writer
                .add_tiles(zoom, &[(843, 388, tile.as_slice())])
                .unwrap();
            // Drop without calling finish()!
        }
        assert!(
            !mbt_path.exists(),
            "dropped MbtilesWriter must not create target file"
        );
        let files = list_dir_filenames(tmp.path());
        assert!(
            files.is_empty(),
            "dropped MbtilesWriter must leave zero temp/sidecar files, found: {files:?}"
        );

        // Existing target with overwrite=true must remain intact if dropped without finish().
        std::fs::write(&mbt_path, b"original-mbtiles").unwrap();
        {
            let mut writer = MbtilesWriter::create(
                &mbt_path,
                MbtilesOptions {
                    overwrite: true,
                    ..MbtilesOptions::default()
                },
            )
            .unwrap();
            writer
                .add_tiles(zoom, &[(843, 388, tile.as_slice())])
                .unwrap();
        }
        assert_eq!(
            std::fs::read(&mbt_path).unwrap(),
            b"original-mbtiles",
            "dropped MbtilesWriter(overwrite=true) must not clobber pre-existing target"
        );
        assert_eq!(
            list_dir_filenames(tmp.path()),
            vec!["aborted.mbtiles".to_string()]
        );
    }
}

#[test]
fn test_pure_rust_cog_budget_guard_resampling_and_jpeg_alpha_rejection() {
    use gehi_core::export::OverviewResampling;
    use gehi_core::{Aoi, ErrorCode};

    let tmp = TempDir::new().unwrap();
    let bbox = BBox::new(116.38, 39.90, 116.42, 39.94).unwrap();
    let grid = RasterGridSpec::from_bbox(&bbox, 14).unwrap();

    // Create a small 4-band RGBA GeoTIFF for budget + JPEG+alpha + resampling checks.
    let src_rgba = tmp.path().join("src_rgba.tif");
    let mut writer = StreamingGeoTiffWriter::create(
        &src_rgba,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Deflate,
            alpha: true,
            ..GeoTiffWriterOptions::default()
        },
    )
    .unwrap();
    let mut tile = RgbTile::solid(0, 0, 0);
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let off = (y * TILE_SIZE + x) * 3;
            tile.data[off] = (x & 0xff) as u8;
            tile.data[off + 1] = (y & 0xff) as u8;
            tile.data[off + 2] = ((x + y) & 0xff) as u8;
        }
    }
    let tiles = Aoi::from_bbox(bbox).tiles_for_zoom(14).unwrap();
    let placed: Vec<(KeyholeTile, &RgbTile)> = tiles.into_iter().map(|t| (t, &tile)).collect();
    for stripe_row in 0..grid.tiles_down() {
        writer
            .write_stripe_from_tiles(stripe_row, &placed, None)
            .unwrap();
    }
    writer.finish_with_overwrite(true).unwrap();

    // 1. max_raster_bytes budget guardrail must reject oversized raster with BudgetExceeded.
    let budget_err = build_cog_or_overviews(
        &src_rgba,
        &tmp.path().join("budget_fail.tif"),
        &CogOptions {
            force_pure_rust: true,
            max_raster_bytes: Some(128),
            overwrite: true,
            ..CogOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(budget_err.code, ErrorCode::BudgetExceeded);

    // 2. 4-band RGBA + JPEG compression must be rejected with InvalidInput.
    let jpeg_alpha_err = build_cog_or_overviews(
        &src_rgba,
        &tmp.path().join("jpeg_alpha_fail.tif"),
        &CogOptions {
            force_pure_rust: true,
            compression: Compression::Jpeg { quality: 85 },
            overwrite: true,
            ..CogOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(jpeg_alpha_err.code, ErrorCode::InvalidInput);

    // 3. Nearest, Bilinear, and Cubic pure-Rust resampling must all succeed cleanly.
    for (label, resampling) in [
        ("nearest", OverviewResampling::Nearest),
        ("bilinear", OverviewResampling::Bilinear),
        ("cubic", OverviewResampling::Cubic),
    ] {
        let dst = tmp.path().join(format!("ov_{label}.tif"));
        let rep = build_cog_or_overviews(
            &src_rgba,
            &dst,
            &CogOptions {
                force_pure_rust: true,
                resampling,
                overview_levels: vec![2, 4],
                overwrite: true,
                ..CogOptions::default()
            },
        )
        .unwrap();
        assert_eq!(rep.backend, CogBackend::PureRustTiledOverviews);
        assert_eq!(rep.overview_levels, vec![2, 4]);
        assert!(dst.is_file() && rep.bytes_written > 0);
    }
}

#[test]
fn test_sanitize_gpkg_table_name_normalizes_edge_cases() {
    use gehi_core::export::sanitize_gpkg_table_name;

    assert_eq!(
        sanitize_gpkg_table_name("ge_2024-05-01_z17"),
        "ge_2024_05_01_z17"
    );
    assert_eq!(sanitize_gpkg_table_name("2024-05-01"), "img_2024_05_01");
    assert_eq!(sanitize_gpkg_table_name(""), "img_");
    let long = "a".repeat(200);
    assert_eq!(sanitize_gpkg_table_name(&long).len(), 128);
}

#[test]
fn test_streaming_pure_rust_cog_jpeg_source_and_temp_spill() {
    use gehi_core::raster::{TiffIfdReader, inspect_geotiff_metadata};
    use gehi_core::tile::Aoi;

    let tmp = tempfile::tempdir().unwrap();
    let src_jpeg = tmp.path().join("src_jpeg.tif");

    // Create a 512x512 RGB JPEG-compressed GeoTIFF (786,432 uncompressed bytes).
    let bbox = BBox::new(0.0, 0.0, 90.0, 90.0).unwrap();
    let aoi = Aoi::from_bbox(bbox);
    let grid = RasterGridSpec::from_bbox(&bbox, 3).unwrap();
    let mut writer = StreamingGeoTiffWriter::create(
        &src_jpeg,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Jpeg { quality: 85 },
            alpha: false,
            ..GeoTiffWriterOptions::default()
        },
    )
    .unwrap();

    let solid = RgbTile::solid(64, 128, 192);
    let tiles = aoi.tiles_for_zoom(3).unwrap();
    let placed: Vec<_> = tiles.iter().map(|t| (t.clone(), &solid)).collect();
    for stripe_row in 0..grid.tiles_down() {
        writer
            .write_stripe_from_tiles(stripe_row, &placed, None)
            .unwrap();
    }
    writer.finish_with_overwrite(true).unwrap();

    // 1. TiffIfdReader must parse JPEG compression (7), EPSG:4326, and decode pixels cleanly.
    let mut reader = TiffIfdReader::open(&src_jpeg).unwrap();
    assert_eq!(reader.compression, 7);
    assert_eq!(reader.bands, 3);
    assert_eq!(reader.epsg_code(), Some(4326));
    let mut stripe = vec![0u8; (reader.width as usize) * 16 * 3];
    let rows = reader.read_stripe(0, 16, &mut stripe).unwrap();
    assert_eq!(rows, 16);
    assert!((i32::from(stripe[0]) - 64).abs() <= 5);
    assert!((i32::from(stripe[1]) - 128).abs() <= 5);
    assert!((i32::from(stripe[2]) - 192).abs() <= 5);

    // 2. Build pure-Rust overviews directly from JPEG source with tight max_raster_bytes
    // smaller than the full image (forcing streaming IFD0 + disk spill for 1/2 plane).
    let full_bytes = u64::from(reader.width) * u64::from(reader.height) * 3;
    let tight_limit = (u64::from(reader.width) * 64 * 3) + 1024;
    assert!(tight_limit < full_bytes);
    let dst_cog = tmp.path().join("jpeg_streamed_ov.tif");
    let rep = build_cog_or_overviews(
        &src_jpeg,
        &dst_cog,
        &CogOptions {
            force_pure_rust: true,
            block_size: 64,
            overview_levels: vec![2, 4],
            max_raster_bytes: Some(tight_limit),
            overwrite: true,
            ..CogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep.backend, CogBackend::PureRustTiledOverviews);
    assert_eq!(rep.overview_levels, vec![2, 4]);
    let meta = inspect_geotiff_metadata(&dst_cog, None).unwrap();
    assert_eq!(meta.width, reader.width);
    assert_eq!(meta.height, reader.height);
}

#[test]
fn test_stac_1_0_item_and_collection_export() {
    use gehi_core::export::{
        PROJ_EXTENSION_URI, STAC_VERSION, StacItemInput, write_stac_collection, write_stac_item,
    };

    let tmp = tempfile::tempdir().unwrap();
    let tif_4326 = tmp.path().join("scene_2024.tif");

    // Write a tiny EPSG:4326 GeoTIFF on disk so from_geotiff_path can inspect it directly.
    let bbox = BBox::new(10.0, 20.0, 15.0, 25.0).unwrap();
    let aoi = gehi_core::tile::Aoi::from_bbox(bbox);
    let grid = RasterGridSpec::from_bbox(&bbox, 3).unwrap();
    let mut writer = StreamingGeoTiffWriter::create(
        &tif_4326,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Deflate,
            alpha: false,
            ..GeoTiffWriterOptions::default()
        },
    )
    .unwrap();
    let solid = RgbTile::solid(120, 130, 140);
    let tiles = aoi.tiles_for_zoom(3).unwrap();
    let placed: Vec<_> = tiles.iter().map(|t| (t.clone(), &solid)).collect();
    for stripe_row in 0..grid.tiles_down() {
        writer
            .write_stripe_from_tiles(stripe_row, &placed, None)
            .unwrap();
    }
    writer.finish_with_overwrite(true).unwrap();

    // 1. Single STAC 1.0.0 Item from disk GeoTIFF
    let item1 = StacItemInput::from_geotiff_path(
        Some("scene-2024".to_owned()),
        &tif_4326,
        "google_earth",
        Some("2024-06-15".to_owned()),
        true,
    )
    .unwrap();
    let item_path = tmp.path().join("scene_2024.stac.json");
    let item_rep = write_stac_item(&item1, &item_path, true).unwrap();
    assert_eq!(item_rep.stac_version, STAC_VERSION);
    let item_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&item_path).unwrap()).unwrap();
    assert_eq!(item_doc["type"], "Feature");
    assert_eq!(item_doc["stac_version"], "1.0.0");
    assert_eq!(item_doc["stac_extensions"][0], PROJ_EXTENSION_URI);
    assert_eq!(item_doc["id"], "scene-2024");
    assert_eq!(item_doc["properties"]["datetime"], "2024-06-15T00:00:00Z");
    assert_eq!(item_doc["properties"]["proj:epsg"], 4326);
    assert_eq!(
        item_doc["properties"]["proj:shape"],
        serde_json::json!([grid.height, grid.width])
    );
    // Verify affine transform order [px_w, 0, origin_x, 0, -px_h, origin_y]
    assert_eq!(
        item_doc["properties"]["proj:transform"][2],
        serde_json::json!(grid.geotransform[0])
    );
    assert_eq!(
        item_doc["properties"]["proj:transform"][5],
        serde_json::json!(grid.geotransform[3])
    );
    assert_eq!(item_doc["assets"]["visual"]["href"], "./scene_2024.tif");
    assert_eq!(
        item_doc["assets"]["visual"]["type"],
        "image/tiff; application=geotiff; profile=cloud-optimized"
    );

    // 2. STAC 1.0.0 Collection aggregating EPSG:4326 + EPSG:3857 items
    let item2 = StacItemInput {
        id: "wayback-2023".to_owned(),
        asset_path: tmp.path().join("wb_2023.tif"),
        thumbnail_path: Some(tmp.path().join("wb_2023.png")),
        source: "esri_wayback".to_owned(),
        datetime: Some("2023-05-01".to_owned()),
        crs: "EPSG:3857".to_owned(),
        width: 512,
        height: 512,
        bands: 3,
        geotransform: [1000.0, 1.0, 0.0, 2000.0, 0.0, -1.0],
        bbox_wgs84: BBox::new(116.0, 39.0, 117.0, 40.0).unwrap(),
        is_cog: false,
        effective_compression: Some("jpeg_passthrough".to_owned()),
        exact_date_ratio: Some(1.0),
        zoom: Some(16),
        release_num: Some(12345),
    };

    let stac_dir = tmp.path().join("stac_out");
    let coll_rep = write_stac_collection(
        "test-coll",
        "Test Collection",
        "Unit test STAC collection",
        &[item1, item2],
        &stac_dir,
        true,
    )
    .unwrap();
    assert_eq!(coll_rep.item_count, 2);
    assert!(coll_rep.collection_path.is_file());

    let coll_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&coll_rep.collection_path).unwrap()).unwrap();
    assert_eq!(coll_doc["type"], "Collection");
    assert_eq!(coll_doc["stac_version"], "1.0.0");
    assert_eq!(
        coll_doc["extent"]["temporal"]["interval"],
        serde_json::json!([["2023-05-01T00:00:00Z", "2024-06-15T00:00:00Z"]])
    );
    let spatial = coll_doc["extent"]["spatial"]["bbox"][0].as_array().unwrap();
    assert!(spatial[0].as_f64().unwrap() <= 10.0);
    assert!(spatial[2].as_f64().unwrap() >= 117.0);

    // Check item relative asset href from stac_out/items/*.json -> ../../wb_2023.tif
    let item2_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&coll_rep.item_paths[1]).unwrap()).unwrap();
    assert_eq!(item2_doc["collection"], "test-coll");
    assert_eq!(item2_doc["properties"]["proj:epsg"], 3857);
    assert_eq!(item2_doc["properties"]["gehi:release_num"], 12345);
    assert_eq!(item2_doc["assets"]["visual"]["href"], "../../wb_2023.tif");
    assert_eq!(
        item2_doc["assets"]["thumbnail"]["href"],
        "../../wb_2023.png"
    );
}
