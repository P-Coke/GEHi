use gehi_core::cache::{CacheConfig, CacheManager, CacheMode};
use gehi_core::egress::allowlist::{validate_google_url, validate_wayback_url};
use gehi_core::egress::{EgressConfig, EgressPool};
use gehi_core::error::ErrorCode;
use gehi_core::provider::{
    EPSG_3857_GEO_KEY_DIRECTORY, GeoCrs, ImagerySource, WEB_MERCATOR_HALF_WORLD,
    WEB_MERCATOR_WORLD_SPAN, WaybackClient, WaybackTile, aoi_to_xyz_tiles, epsg3857_to_lon_lat,
    lon_lat_to_epsg3857, lon_lat_to_xyz, parse_wayback_config_json, write_wayback_geotiff,
    xyz_to_epsg3857_bounds, xyz_to_wgs84_bounds,
};
use gehi_core::raster::{
    Compression, RgbTile, TILE_SIZE, inspect_geotiff_metadata, validate_and_decode_jpeg,
};
use gehi_core::tile::{Aoi, BBox, PackedDate};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use tiff_core::{ByteOrder, Compression as TiffCompression, Predictor};
use tiff_writer::JpegOptions;
use tiff_writer::compress::{BlockEncodingOptions, compress_block};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_synthetic_jpeg(rgb: &RgbTile, quality: u8) -> Vec<u8> {
    let jpeg_opts = JpegOptions { quality };
    compress_block(
        rgb.as_slice(),
        BlockEncodingOptions {
            byte_order: ByteOrder::LittleEndian,
            compression: TiffCompression::Jpeg,
            predictor: Predictor::None,
            samples_per_pixel: 3,
            row_width_pixels: TILE_SIZE,
            jpeg_options: Some(&jpeg_opts),
            jpeg_sampling: Some([2, 2]),
            deflate_level: None,
        },
        0,
    )
    .expect("synthetic JPEG encoding should succeed")
}

fn find_gdalinfo() -> Option<PathBuf> {
    gehi_core::gdal::discover_gdalinfo(None)
}

fn run_gdalinfo_json(gdalinfo: &Path, tif_path: &Path) -> serde_json::Value {
    let output = Command::new(gdalinfo)
        .arg("-json")
        .arg(tif_path)
        .output()
        .expect("failed to execute gdalinfo");
    assert!(
        output.status.success(),
        "gdalinfo failed on {}: {}",
        tif_path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("gdalinfo output should be valid JSON")
}

// ---------------------------------------------------------------------------
// 1. Allowlist Positive & Negative Tests for Esri World Imagery Wayback
// ---------------------------------------------------------------------------

#[test]
fn allowlist_accepts_canonical_wayback_endpoints() {
    let valid_urls = [
        "https://s3-us-west-2.amazonaws.com/config.maptiles.arcgis.com/waybackconfig.json",
        "https://s3-us-west-2.amazonaws.com:443/config.maptiles.arcgis.com/waybackconfig.json",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/22869/15/12345/23456",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/WMTS/1.0.0/default028mm/MapServer/tile/22869/15/12345/23456",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap/22869/15/12345/23456",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap/22869/15/12345/23456?f=json",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap/22869/15/12345/23456/16/16",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap/22869/15/12345/23456/32/4?f=json",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/world_imagery/mapserver/tile/10/0/0/0",
        "https://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_2024_r05/MapServer",
        "https://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_2024_r05/MapServer/4/query?where=1=1&f=json",
    ];

    for url in valid_urls {
        assert!(
            validate_wayback_url(url).is_ok(),
            "expected validate_wayback_url to accept: {url}"
        );
        assert!(
            validate_google_url(url).is_ok(),
            "expected EgressPool allowlist (validate_google_url) to accept: {url}"
        );
    }
}

#[test]
fn allowlist_rejects_malformed_and_disallowed_wayback_urls() {
    let invalid_urls = [
        // Wrong scheme / port
        "http://s3-us-west-2.amazonaws.com/config.maptiles.arcgis.com/waybackconfig.json",
        "https://s3-us-west-2.amazonaws.com:8443/config.maptiles.arcgis.com/waybackconfig.json",
        "http://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/5/1/2",
        "https://wayback.maptiles.arcgis.com:8080/arcgis/rest/services/World_Imagery/MapServer/tile/10/5/1/2",
        // Wrong S3 bucket/object or extra query
        "https://s3-us-west-2.amazonaws.com/other-bucket/waybackconfig.json",
        "https://s3-us-west-2.amazonaws.com/config.maptiles.arcgis.com/waybackconfig.json?foo=bar",
        // Path traversal / userinfo / fragment / percent encoding
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/../Other/tile/10/5/1/2",
        "https://user:pass@wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/5/1/2",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/5/1/2#frag",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/%35/1/2",
        // Invalid tile/tilemap parameters (release=0, z>23, leading zero, extra query)
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/0/5/1/2",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/24/1/2",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/05/1/2",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/5/1/2?extra=1",
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap/10/5/1/2?f=html",
        // Wrong service on metadata host
        "https://metadata.maptiles.arcgis.com/arcgis/rest/services/Other_Service/MapServer/4/query",
        "https://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_2024_r05/MapServer/4/delete",
        // Host spoofing
        "https://wayback.maptiles.arcgis.com.evil.com/arcgis/rest/services/World_Imagery/MapServer/tile/10/5/1/2",
        "https://khmdb.google.com/dbRoot.v5?db=tm&hl=en&gl=us&output=proto",
    ];

    for url in invalid_urls {
        let err = validate_wayback_url(url)
            .expect_err(&format!("expected validate_wayback_url to reject: {url}"));
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }
}

// ---------------------------------------------------------------------------
// 2. Web Mercator (EPSG:3857) Tile Math & Bounds Tests
// ---------------------------------------------------------------------------

#[test]
fn web_mercator_tile_math_and_bounds() {
    // Zoom 0: single world tile (0, 0)
    let t0 = lon_lat_to_xyz(0.0, 0.0, 0).unwrap();
    assert_eq!(t0, WaybackTile { z: 0, x: 0, y: 0 });
    let (min_x, min_y, max_x, max_y) = xyz_to_epsg3857_bounds(t0);
    assert!((min_x + WEB_MERCATOR_HALF_WORLD).abs() < 1e-6);
    assert!((max_x - WEB_MERCATOR_HALF_WORLD).abs() < 1e-6);
    assert!((min_y + WEB_MERCATOR_HALF_WORLD).abs() < 1e-6);
    assert!((max_y - WEB_MERCATOR_HALF_WORLD).abs() < 1e-6);

    // Zoom 1: NE quadrant (+10, +10) -> x=1, y=0; SW quadrant (-10, -10) -> x=0, y=1
    assert_eq!(
        lon_lat_to_xyz(10.0, 10.0, 1).unwrap(),
        WaybackTile { z: 1, x: 1, y: 0 }
    );
    assert_eq!(
        lon_lat_to_xyz(-10.0, -10.0, 1).unwrap(),
        WaybackTile { z: 1, x: 0, y: 1 }
    );

    // Round-trip projection accuracy at Beijing (116.3913, 39.9075)
    let (mx, my) = lon_lat_to_epsg3857(116.3913, 39.9075);
    let (lon_rt, lat_rt) = epsg3857_to_lon_lat(mx, my);
    assert!((lon_rt - 116.3913).abs() < 1e-9);
    assert!((lat_rt - 39.9075).abs() < 1e-9);

    // Tile bounds contain the queried point
    let t15 = lon_lat_to_xyz(116.3913, 39.9075, 15).unwrap();
    let wgs_bounds = xyz_to_wgs84_bounds(t15);
    assert!(wgs_bounds.contains_point(116.3913, 39.9075));

    // AOI enumeration covers exact expected tiles
    let aoi = Aoi::from_bbox(BBox::new(116.39, 39.90, 116.41, 39.92).unwrap());
    let tiles = aoi_to_xyz_tiles(&aoi, 14).unwrap();
    assert!(!tiles.is_empty());
    let mut prev: Option<(u32, u32)> = None;
    for t in &tiles {
        assert_eq!(t.z, 14);
        assert!(aoi.bounds().intersects(&t.wgs84_bounds()));
        if let Some((py, px)) = prev {
            assert!(
                (t.y, t.x) > (py, px),
                "tiles should be strictly ordered row-major"
            );
        }
        prev = Some((t.y, t.x));
    }

    // ImagerySource enum parsing & GeoCrs tags
    assert_eq!(
        "wayback".parse::<ImagerySource>().unwrap(),
        ImagerySource::Wayback
    );
    assert_eq!(
        "google".parse::<ImagerySource>().unwrap(),
        ImagerySource::Google
    );
    assert_eq!("all".parse::<ImagerySource>().unwrap(), ImagerySource::All);
    assert_eq!(GeoCrs::Epsg3857.as_str(), "EPSG:3857");
    assert_eq!(
        GeoCrs::Epsg3857.geo_key_directory(),
        &EPSG_3857_GEO_KEY_DIRECTORY
    );
}

// ---------------------------------------------------------------------------
// 3. Local Mock HTTP Server: Config, Tilemap Chain, Tile Download & EPSG:3857 GeoTIFF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mock_wayback_catalog_tilemap_chain_download_and_epsg3857_geotiff() {
    let tmp = TempDir::new().unwrap();
    let z: u8 = 12;
    let center_lon = 116.3913;
    let center_lat = 39.9075;
    let tile = lon_lat_to_xyz(center_lon, center_lat, z).unwrap();

    // Prepare synthetic JPEG
    let tile_rgb_50000 = RgbTile::solid(200, 60, 40);
    let tile_jpeg_50000 = make_synthetic_jpeg(&tile_rgb_50000, 95);

    let mut routes_map: HashMap<String, (u16, String, Vec<u8>)> = HashMap::new();
    let mut hits_map: HashMap<String, AtomicUsize> = HashMap::new();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());

    // 5 releases in catalog:
    //   50000 (2025-06-01): select=[40000] -> skips 50000, records 40000, jumps past 40000 to 30000!
    //   45000 (2024-12-01): SKIPPED (never queried because 50000 selected 40000!)
    //   40000 (2024-06-01): SKIPPED (already recorded via select=[40000]!)
    //   30000 (2023-01-15): data=[1], no select -> unique change, records 30000, advances to 20000
    //   20000 (2020-03-10): data=[0] -> no imagery at this zoom/tile
    let config_json = serde_json::json!({
        "50000": {
            "itemTitle": "World Imagery (Wayback 2025-06-01)",
            "itemURL": format!("{base_url}/tile/50000/{{level}}/{{row}}/{{col}}"),
            "metadataLayerUrl": "https://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_2025_r06/MapServer"
        },
        "45000": {
            "itemTitle": "World Imagery (Wayback 2024-12-01)",
            "itemURL": format!("{base_url}/tile/45000/{{level}}/{{row}}/{{col}}")
        },
        "40000": {
            "itemTitle": "World Imagery (Wayback 2024-06-01)",
            "itemURL": format!("{base_url}/tile/40000/{{level}}/{{row}}/{{col}}")
        },
        "30000": {
            "itemTitle": "World Imagery (Wayback 2023-01-15)",
            "itemURL": format!("{base_url}/tile/30000/{{level}}/{{row}}/{{col}}")
        },
        "20000": {
            "itemTitle": "World Imagery (Wayback 2020-03-10)",
            "itemURL": format!("{base_url}/tile/20000/{{level}}/{{row}}/{{col}}")
        }
    });
    let config_bytes = serde_json::to_vec(&config_json).unwrap();

    // Verify pure parser directly
    let parsed_releases = parse_wayback_config_json(&config_bytes).unwrap();
    assert_eq!(parsed_releases.len(), 5);
    assert_eq!(parsed_releases[0].release_num, 50000);
    assert_eq!(
        parsed_releases[0].release_date,
        PackedDate::parse_iso("2025-06-01").unwrap()
    );
    assert_eq!(parsed_releases[4].release_num, 20000);

    routes_map.insert(
        "/waybackconfig.json".to_string(),
        (200, "application/json".to_string(), config_bytes),
    );
    hits_map.insert("/waybackconfig.json".to_string(), AtomicUsize::new(0));

    let tm_50000 = format!("/tilemap/50000/{}/{}/{}", tile.z, tile.y, tile.x);
    let tm_45000 = format!("/tilemap/45000/{}/{}/{}", tile.z, tile.y, tile.x);
    let tm_40000 = format!("/tilemap/40000/{}/{}/{}", tile.z, tile.y, tile.x);
    let tm_30000 = format!("/tilemap/30000/{}/{}/{}", tile.z, tile.y, tile.x);
    let tm_20000 = format!("/tilemap/20000/{}/{}/{}", tile.z, tile.y, tile.x);

    routes_map.insert(
        tm_50000.clone(),
        (
            200,
            "application/json".to_string(),
            br#"{"data":[1],"select":[40000]}"#.to_vec(),
        ),
    );
    routes_map.insert(
        tm_45000.clone(),
        (
            200,
            "application/json".to_string(),
            br#"{"data":[1]}"#.to_vec(),
        ),
    );
    routes_map.insert(
        tm_40000.clone(),
        (
            200,
            "application/json".to_string(),
            br#"{"data":[1]}"#.to_vec(),
        ),
    );
    routes_map.insert(
        tm_30000.clone(),
        (
            200,
            "application/json".to_string(),
            br#"{"data":[1]}"#.to_vec(),
        ),
    );
    routes_map.insert(
        tm_20000.clone(),
        (
            200,
            "application/json".to_string(),
            br#"{"data":[0]}"#.to_vec(),
        ),
    );
    for p in [&tm_50000, &tm_45000, &tm_40000, &tm_30000, &tm_20000] {
        hits_map.insert(p.clone(), AtomicUsize::new(0));
    }

    let tile_path_40000 = format!("/tile/40000/{}/{}/{}", tile.z, tile.y, tile.x);
    routes_map.insert(
        tile_path_40000.clone(),
        (200, "image/jpeg".to_string(), tile_jpeg_50000.clone()),
    );
    hits_map.insert(tile_path_40000.clone(), AtomicUsize::new(0));

    let routes = Arc::new(routes_map);
    let hits = Arc::new(hits_map);

    let routes_bg = Arc::clone(&routes);
    let hits_bg = Arc::clone(&hits);
    let server_handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let routes = Arc::clone(&routes_bg);
            let hits = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = match socket.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    _ => return,
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                if let Some(counter) = hits.get(path) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }

                let (status, content_type, body) = match routes.get(path) {
                    Some((s, ct, b)) => (*s, ct.as_str(), b.as_slice()),
                    None => (404, "text/plain", b"not found".as_slice()),
                };
                let status_text = if status == 200 { "OK" } else { "Not Found" };
                let header = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    // Build EgressPool (custom hosts allowed for localhost mock) + CacheManager (Full mode to test L2 & L3)
    let egress = Arc::new(
        EgressPool::with_options(
            vec![EgressConfig::direct()],
            Duration::from_secs(5),
            1,
            true,
            true,
            None,
        )
        .unwrap(),
    );
    let cache = Arc::new(
        CacheManager::new(CacheConfig {
            dir: tmp.path().join("cache"),
            mode: CacheMode::Full,
            ..CacheConfig::default()
        })
        .unwrap(),
    );

    let client = WaybackClient::with_base_urls(
        Arc::clone(&egress),
        Arc::clone(&cache),
        format!("{base_url}/waybackconfig.json"),
        format!("{base_url}/tilemap"),
    );

    // 1. Fetch catalog twice -> second call must hit L1/L2 cache (only 1 HTTP request!)
    let rels1 = client.fetch_releases(false).await.unwrap();
    let rels2 = client.fetch_releases(false).await.unwrap();
    assert_eq!(rels1.len(), 5);
    assert_eq!(rels1, rels2);
    assert_eq!(hits["/waybackconfig.json"].load(Ordering::SeqCst), 1);

    // 2. Query local changes via tilemap skip-chain -> must return ONLY [40000, 30000]
    //    and MUST NOT request 45000 or 40000 tilemap endpoints!
    let local_changes = client
        .query_local_changes(center_lon, center_lat, z)
        .await
        .unwrap();
    let nums: Vec<u32> = local_changes.iter().map(|r| r.release_num).collect();
    assert_eq!(nums, vec![40000, 30000]);
    assert_eq!(hits[&tm_50000].load(Ordering::SeqCst), 1);
    assert_eq!(
        hits[&tm_45000].load(Ordering::SeqCst),
        0,
        "45000 must be skipped by select=[40000]"
    );
    assert_eq!(
        hits[&tm_40000].load(Ordering::SeqCst),
        0,
        "40000 must be skipped after select=[40000]"
    );
    assert_eq!(hits[&tm_30000].load(Ordering::SeqCst), 1);
    assert_eq!(hits[&tm_20000].load(Ordering::SeqCst), 1);

    // 3. Query AOI availability with date filter (should reuse cached tilemap entries -> 0 extra hits!)
    let tile_bbox = xyz_to_wgs84_bounds(tile);
    let small_bbox = BBox::new(
        tile_bbox.west + 0.001,
        tile_bbox.south + 0.001,
        tile_bbox.east - 0.001,
        tile_bbox.north - 0.001,
    )
    .unwrap();
    let aoi = Aoi::from_bbox(small_bbox);
    let cov = client
        .query_aoi_availability(
            &aoi,
            z,
            Some(PackedDate::parse_iso("2024-01-01").unwrap()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(cov.len(), 1);
    assert_eq!(cov[0].release_num, 40000);
    assert_eq!(cov[0].changed_tiles, 1);
    assert_eq!(cov[0].sampled_tiles, 1);
    assert!((cov[0].coverage_ratio - 1.0).abs() < 1e-9);
    assert_eq!(
        hits[&tm_50000].load(Ordering::SeqCst),
        1,
        "tilemap must be cached"
    );

    // 4. Fetch tile JPEG twice -> second call hits L1/L3 cache (only 1 HTTP request!)
    let rel_40000 = &local_changes[0];
    let jpg1 = client.fetch_tile_jpeg(rel_40000, tile).await.unwrap();
    let jpg2 = client.fetch_tile_jpeg(rel_40000, tile).await.unwrap();
    assert_eq!(jpg1, jpg2);
    assert_eq!(hits[&tile_path_40000].load(Ordering::SeqCst), 1);
    let decoded = validate_and_decode_jpeg(&jpg1).unwrap();
    let center_px = decoded.pixel(128, 128);
    assert!((center_px[0] as i16 - 200).abs() <= 4);

    // 5. Write native EPSG:3857 tiled GeoTIFF & verify overwrite=false protection
    let tif_path = tmp.path().join("wayback_3857.tif");
    let report = write_wayback_geotiff(
        &aoi,
        z,
        rel_40000,
        &[(tile, decoded.clone())],
        &tif_path,
        Compression::Deflate,
        true,
        true,
        false,
    )
    .unwrap();

    assert_eq!(report.crs, "EPSG:3857");
    assert_eq!(report.release_num, 40000);
    assert_eq!(report.bands, 4);
    assert!(report.width > 0 && report.height > 0);
    assert!(report.bytes_written > 0);

    // Verify expected exact meter pixel size at zoom 12
    let expected_px_m = WEB_MERCATOR_WORLD_SPAN / ((TILE_SIZE as u64) << z) as f64;
    assert!((report.geotransform[1] - expected_px_m).abs() < 1e-9);
    assert!((report.geotransform[5] + expected_px_m).abs() < 1e-9);

    // overwrite=false must reject existing file with ErrorCode::Io
    let dup_err = write_wayback_geotiff(
        &aoi,
        z,
        rel_40000,
        &[(tile, decoded)],
        &tif_path,
        Compression::Deflate,
        true,
        true,
        false,
    )
    .unwrap_err();
    assert_eq!(dup_err.code, ErrorCode::Io);

    // 5b. Concurrent row-stripe streaming download_geotiff must match write_wayback_geotiff
    let streamed_tif = tmp.path().join("wayback_3857_streamed.tif");
    let streamed_report = client
        .download_geotiff(
            &aoi,
            z,
            rel_40000,
            &streamed_tif,
            Compression::Deflate,
            true,
            true,
            false,
        )
        .await
        .expect("streaming Wayback download_geotiff");
    assert_eq!(streamed_report.width, report.width);
    assert_eq!(streamed_report.height, report.height);
    assert_eq!(streamed_report.geotransform, report.geotransform);
    assert_eq!(streamed_report.tiles_written, report.tiles_written);

    // 6. Pure-Rust GeoTIFF metadata verification (always runs, even without GDAL)
    let meta = inspect_geotiff_metadata(&tif_path, None).expect("inspect GeoTIFF metadata");
    assert_eq!(meta.width, report.width);
    assert_eq!(meta.height, report.height);
    for (i, expected) in report.geotransform.iter().enumerate() {
        assert!(
            (meta.geotransform[i] - expected).abs() < 1e-6,
            "pure-Rust geoTransform[{i}] mismatch: actual={}, expected={expected}",
            meta.geotransform[i]
        );
    }

    // 7. Verify native EPSG:3857 GeoTIFF with gdalinfo -json (when installed)
    if let Some(gdalinfo) = find_gdalinfo() {
        let info = run_gdalinfo_json(&gdalinfo, &tif_path);

        // Assert CRS is EPSG:3857
        let wkt = info["coordinateSystem"]["wkt"].as_str().unwrap_or("");
        assert!(
            wkt.contains("3857") || wkt.contains("Pseudo-Mercator"),
            "expected EPSG:3857 in gdalinfo WKT, got: {wkt}"
        );

        // Assert exact meter GeoTransform
        let gt = info["geoTransform"].as_array().expect("geoTransform array");
        assert_eq!(gt.len(), 6);
        for (i, expected) in report.geotransform.iter().enumerate() {
            let actual = gt[i].as_f64().unwrap();
            assert!(
                (actual - expected).abs() < 1e-6,
                "geoTransform[{i}] mismatch: gdalinfo={actual}, expected={expected}"
            );
        }

        // Assert 256x256 tiling on all bands
        let bands = info["bands"].as_array().expect("bands array");
        assert_eq!(bands.len(), 4);
        for band in bands {
            let block = band["block"].as_array().expect("block size array");
            assert_eq!(block[0].as_u64(), Some(256));
            assert_eq!(block[1].as_u64(), Some(256));
        }
    } else if std::env::var("GEHI_REQUIRE_GDAL").ok().as_deref() == Some("1") {
        panic!("GEHI_REQUIRE_GDAL=1 is set, but gdalinfo was not found on PATH/CONDA_PREFIX");
    } else {
        eprintln!(
            "[skip] gdalinfo not found; skipping external GDAL verification for wayback GeoTIFF"
        );
    }

    server_handle.abort();
}

#[test]
fn parse_wayback_config_normalizes_http_to_https_and_preserves_localhost() {
    let config_json = serde_json::json!({
        "22869": {
            "itemTitle": "World Imagery (Wayback 2024-12-12)",
            "itemURL": "http://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/WMTS/1.0.0/default028mm/MapServer/tile/22869/{level}/{row}/{col}",
            "metadataLayerUrl": "http://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_2024_r12/MapServer"
        },
        "10001": {
            "itemTitle": "World Imagery (Wayback 2023-05-01)",
            "itemURL": "http://127.0.0.1:18080/tile/10001/{level}/{row}/{col}",
            "metadataLayerUrl": "http://localhost:18080/meta/10001"
        },
        "10002": {
            "itemTitle": "World Imagery (Wayback 2022-01-01)",
            "itemURL": "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10002/{level}/{row}/{col}"
        }
    });
    let bytes = serde_json::to_vec(&config_json).unwrap();
    let releases = parse_wayback_config_json(&bytes).unwrap();
    assert_eq!(releases.len(), 3);

    // Public HTTP URLs are normalized to HTTPS
    let r22869 = releases.iter().find(|r| r.release_num == 22869).unwrap();
    assert_eq!(
        r22869.tile_url_template,
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/WMTS/1.0.0/default028mm/MapServer/tile/22869/{level}/{row}/{col}"
    );
    assert_eq!(
        r22869.metadata_url.as_deref(),
        Some(
            "https://metadata.maptiles.arcgis.com/arcgis/rest/services/World_Imagery_Metadata_2024_r12/MapServer"
        )
    );
    let expanded = r22869.tile_url(WaybackTile {
        z: 16,
        x: 53958,
        y: 24851,
    });
    assert!(expanded.starts_with("https://wayback.maptiles.arcgis.com/"));
    assert!(validate_wayback_url(&expanded).is_ok());

    // Localhost / 127.0.0.1 HTTP URLs stay intact for mock tests
    let r10001 = releases.iter().find(|r| r.release_num == 10001).unwrap();
    assert_eq!(
        r10001.tile_url_template,
        "http://127.0.0.1:18080/tile/10001/{level}/{row}/{col}"
    );
    assert_eq!(
        r10001.metadata_url.as_deref(),
        Some("http://localhost:18080/meta/10001")
    );

    // Already-HTTPS URLs remain unchanged
    let r10002 = releases.iter().find(|r| r.release_num == 10002).unwrap();
    assert_eq!(
        r10002.tile_url_template,
        "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/10002/{level}/{row}/{col}"
    );
}

// ---------------------------------------------------------------------------
// 4. Parallel Speculative Segment Skip-Chain Correctness & Latency Tests
// ---------------------------------------------------------------------------

fn make_synthetic_releases(
    count: usize,
    base_url: &str,
) -> Vec<gehi_core::provider::WaybackRelease> {
    // Build `count` releases ordered newest-first with strictly decreasing dates & release_nums.
    let mut releases = Vec::with_capacity(count);
    for i in 0..count {
        let release_num = (100_000 - i * 100) as u32;
        // Generate valid calendar dates stepping backward across years/months/days.
        let total_days = i as u32;
        let year = 2025 - (total_days / 336);
        let rem = total_days % 336;
        let month = 12 - (rem / 28);
        let day = 28 - (rem % 28);
        let date_str = format!("{year:04}-{month:02}-{day:02}");
        let release_date = PackedDate::parse_iso(&date_str).unwrap();
        releases.push(gehi_core::provider::WaybackRelease {
            release_num,
            release_date,
            item_title: format!("World Imagery (Wayback {date_str})"),
            tile_url_template: format!("{base_url}/tile/{release_num}/{{level}}/{{row}}/{{col}}"),
            metadata_url: None,
        });
    }
    releases
}

async fn spawn_delayed_tilemap_server(
    routes: HashMap<String, Vec<u8>>,
    delay: Duration,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let routes = Arc::new(routes);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let routes = Arc::clone(&routes);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = match socket.read(&mut buf).await {
                    Ok(n) if n > 0 => n,
                    _ => return,
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }

                let (status, body) = match routes.get(path) {
                    Some(b) => (200, b.as_slice()),
                    None => (404, b"not found".as_slice()),
                };
                let status_text = if status == 200 { "OK" } else { "Not Found" };
                let header = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body).await;
            });
        }
    });

    (base_url, handle)
}

fn make_test_wayback_client(tmp: &TempDir, base_url: &str) -> WaybackClient {
    let egress = Arc::new(
        EgressPool::with_options(
            vec![EgressConfig::direct()],
            Duration::from_secs(5),
            1,
            true,
            true,
            None,
        )
        .unwrap(),
    );
    let cache = Arc::new(
        CacheManager::new(CacheConfig {
            dir: tmp.path().join("cache"),
            mode: CacheMode::Full,
            ..CacheConfig::default()
        })
        .unwrap(),
    );
    WaybackClient::with_base_urls(
        egress,
        cache,
        format!("{base_url}/waybackconfig.json"),
        format!("{base_url}/tilemap"),
    )
}

#[tokio::test]
async fn parallel_segment_skip_chain_matches_serial_and_accelerates_latency() {
    let tile = WaybackTile {
        z: 15,
        x: 26979,
        y: 12425,
    };

    // 60 releases with 12 distinct change points spread across the catalog.
    let change_indices: [usize; 12] = [3, 7, 12, 18, 23, 29, 34, 40, 45, 50, 54, 59];

    let placeholder_releases = make_synthetic_releases(60, "http://127.0.0.1");
    let mut routes = HashMap::new();
    for (i, rel) in placeholder_releases.iter().enumerate() {
        let &cp_idx = change_indices
            .iter()
            .find(|&&c| c >= i)
            .expect("every index <= 59 has a change point");
        let sel_num = placeholder_releases[cp_idx].release_num;
        let path = format!(
            "/tilemap/{}/{}/{}/{}",
            rel.release_num, tile.z, tile.y, tile.x
        );
        let body = format!(r#"{{"data":[1],"select":[{sel_num}]}}"#).into_bytes();
        routes.insert(path, body);
    }

    let delay = Duration::from_millis(60);
    let (base_url, server_handle) = spawn_delayed_tilemap_server(routes, delay).await;
    let releases = make_synthetic_releases(60, &base_url);
    let tmp = TempDir::new().unwrap();
    let client = make_test_wayback_client(&tmp, &base_url);

    let start = std::time::Instant::now();
    let discovered = client
        .query_local_changes_for_tile(&releases, tile)
        .await
        .unwrap();
    let elapsed = start.elapsed();

    let expected_nums: Vec<u32> = change_indices
        .iter()
        .map(|&idx| releases[idx].release_num)
        .collect();
    let actual_nums: Vec<u32> = discovered.iter().map(|r| r.release_num).collect();

    assert_eq!(
        actual_nums, expected_nums,
        "parallel skip-chain must return the exact 12 change points in newest-first order"
    );

    // Serial skip-chain would take 12 * 60ms = 720ms; parallel segments must finish much faster.
    assert!(
        elapsed < Duration::from_millis(420),
        "expected parallel skip-chain to complete in < 420ms (serial ~720ms), took {elapsed:?}"
    );

    server_handle.abort();
}

#[tokio::test]
async fn parallel_segment_skip_chain_edge_cases() {
    let tile = WaybackTile {
        z: 14,
        x: 13489,
        y: 6212,
    };

    // Edge case 1a: Single plateau (all 40 releases point to oldest release, has_tile=1).
    {
        let n = 40;
        let placeholder = make_synthetic_releases(n, "http://127.0.0.1");
        let oldest_num = placeholder[n - 1].release_num;
        let mut routes = HashMap::new();
        for rel in &placeholder {
            let path = format!(
                "/tilemap/{}/{}/{}/{}",
                rel.release_num, tile.z, tile.y, tile.x
            );
            let body = format!(r#"{{"data":[1],"select":[{oldest_num}]}}"#).into_bytes();
            routes.insert(path, body);
        }
        let (base_url, server) = spawn_delayed_tilemap_server(routes, Duration::ZERO).await;
        let releases = make_synthetic_releases(n, &base_url);
        let tmp = TempDir::new().unwrap();
        let client = make_test_wayback_client(&tmp, &base_url);

        let discovered = client
            .query_local_changes_for_tile(&releases, tile)
            .await
            .unwrap();
        let nums: Vec<u32> = discovered.iter().map(|r| r.release_num).collect();
        assert_eq!(nums, vec![oldest_num]);
        server.abort();
    }

    // Edge case 1b: 0 changes (all 40 releases have has_tile=0 pointing to oldest).
    {
        let n = 40;
        let placeholder = make_synthetic_releases(n, "http://127.0.0.1");
        let oldest_num = placeholder[n - 1].release_num;
        let mut routes = HashMap::new();
        for rel in &placeholder {
            let path = format!(
                "/tilemap/{}/{}/{}/{}",
                rel.release_num, tile.z, tile.y, tile.x
            );
            let body = format!(r#"{{"data":[0],"select":[{oldest_num}]}}"#).into_bytes();
            routes.insert(path, body);
        }
        let (base_url, server) = spawn_delayed_tilemap_server(routes, Duration::ZERO).await;
        let releases = make_synthetic_releases(n, &base_url);
        let tmp = TempDir::new().unwrap();
        let client = make_test_wayback_client(&tmp, &base_url);

        let discovered = client
            .query_local_changes_for_tile(&releases, tile)
            .await
            .unwrap();
        assert!(
            discovered.is_empty(),
            "expected 0 changes when all data=[0]"
        );
        server.abort();
    }

    // Edge case 2: Every release changes (30 releases, each selects itself).
    {
        let n = 30;
        let placeholder = make_synthetic_releases(n, "http://127.0.0.1");
        let mut routes = HashMap::new();
        for rel in &placeholder {
            let path = format!(
                "/tilemap/{}/{}/{}/{}",
                rel.release_num, tile.z, tile.y, tile.x
            );
            let body = format!(r#"{{"data":[1],"select":[{}]}}"#, rel.release_num).into_bytes();
            routes.insert(path, body);
        }
        let (base_url, server) = spawn_delayed_tilemap_server(routes, Duration::ZERO).await;
        let releases = make_synthetic_releases(n, &base_url);
        let tmp = TempDir::new().unwrap();
        let client = make_test_wayback_client(&tmp, &base_url);

        let discovered = client
            .query_local_changes_for_tile(&releases, tile)
            .await
            .unwrap();
        let actual: Vec<u32> = discovered.iter().map(|r| r.release_num).collect();
        let expected: Vec<u32> = releases.iter().map(|r| r.release_num).collect();
        assert_eq!(actual, expected);
        server.abort();
    }

    // Edge case 3: Sparse `has_tile=0` gaps mixed with `select` plateaus and `select`-less entries.
    {
        let n = 40;
        let placeholder = make_synthetic_releases(n, "http://127.0.0.1");
        let mut routes = HashMap::new();
        // Segment layout over 0..40:
        //   0..=5:   data=[0], select=[rel[5]]   (gap plateau -> no change)
        //   6..=11:  data=[1], select=[rel[11]]  (change at 11)
        //   12..=15: data=[0], no select         (individual gaps -> no change)
        //   16:      data=[1], no select         (change at 16)
        //   17..=24: data=[1], select=[rel[24]]  (change at 24)
        //   25..=32: data=[0], select=[rel[32]]  (gap plateau spanning an anchor -> no change)
        //   33..=37: data=[1], select=[rel[37]]  (change at 37)
        //   38..=39: data=[0], no select         (trailing gaps -> no change)
        for (i, rel) in placeholder.iter().enumerate() {
            let path = format!(
                "/tilemap/{}/{}/{}/{}",
                rel.release_num, tile.z, tile.y, tile.x
            );
            let body = match i {
                0..=5 => format!(
                    r#"{{"data":[0],"select":[{}]}}"#,
                    placeholder[5].release_num
                ),
                6..=11 => format!(
                    r#"{{"data":[1],"select":[{}]}}"#,
                    placeholder[11].release_num
                ),
                12..=15 => r#"{"data":[0]}"#.to_string(),
                16 => r#"{"data":[1]}"#.to_string(),
                17..=24 => format!(
                    r#"{{"data":[1],"select":[{}]}}"#,
                    placeholder[24].release_num
                ),
                25..=32 => format!(
                    r#"{{"data":[0],"select":[{}]}}"#,
                    placeholder[32].release_num
                ),
                33..=37 => format!(
                    r#"{{"data":[1],"select":[{}]}}"#,
                    placeholder[37].release_num
                ),
                _ => r#"{"data":[0]}"#.to_string(),
            };
            routes.insert(path, body.into_bytes());
        }

        let (base_url, server) = spawn_delayed_tilemap_server(routes, Duration::ZERO).await;
        let releases = make_synthetic_releases(n, &base_url);
        let tmp = TempDir::new().unwrap();
        let client = make_test_wayback_client(&tmp, &base_url);

        let discovered = client
            .query_local_changes_for_tile(&releases, tile)
            .await
            .unwrap();
        let actual: Vec<u32> = discovered.iter().map(|r| r.release_num).collect();
        let expected: Vec<u32> = [11, 16, 24, 37]
            .iter()
            .map(|&idx| releases[idx].release_num)
            .collect();
        assert_eq!(actual, expected);
        server.abort();
    }
}

#[test]
fn select_wayback_release_handles_all_policies_tiebreaks_and_max_diff() {
    use gehi_core::DateMatchPolicy;
    use gehi_core::provider::{WaybackRelease, select_wayback_release};

    let mk = |num: u32, iso: &str| WaybackRelease {
        release_num: num,
        release_date: PackedDate::parse_iso(iso).unwrap(),
        item_title: format!("Wayback {iso} #{num}"),
        tile_url_template: "https://example.com/{level}/{row}/{col}".to_owned(),
        metadata_url: None,
    };

    let releases = vec![
        mk(400, "2024-06-20"),
        mk(300, "2024-06-10"),
        mk(201, "2024-06-05"),
        mk(200, "2024-06-05"),
        mk(100, "2024-05-01"),
    ];

    // None target_date -> first (latest) release
    assert_eq!(
        select_wayback_release(&releases, None, DateMatchPolicy::Exact, None)
            .unwrap()
            .release_num,
        400
    );

    // Exact prefers highest release_num on same date
    let d_0605 = Some(PackedDate::parse_iso("2024-06-05").unwrap());
    assert_eq!(
        select_wayback_release(&releases, d_0605, DateMatchPolicy::Exact, None)
            .unwrap()
            .release_num,
        201
    );

    // OnOrBefore
    let d_0608 = Some(PackedDate::parse_iso("2024-06-08").unwrap());
    assert_eq!(
        select_wayback_release(&releases, d_0608, DateMatchPolicy::OnOrBefore, None)
            .unwrap()
            .release_num,
        201
    );

    // OnOrAfter
    assert_eq!(
        select_wayback_release(&releases, d_0608, DateMatchPolicy::OnOrAfter, None)
            .unwrap()
            .release_num,
        300
    );

    // Closest tie-break: 2024-06-15 is 5 days from 2024-06-10 AND 5 days from 2024-06-20 -> prefers earlier (300)
    let d_0615 = Some(PackedDate::parse_iso("2024-06-15").unwrap());
    assert_eq!(
        select_wayback_release(&releases, d_0615, DateMatchPolicy::Closest, None)
            .unwrap()
            .release_num,
        300
    );

    // max_date_diff_days rejection
    let err =
        select_wayback_release(&releases, d_0615, DateMatchPolicy::Closest, Some(2)).unwrap_err();
    assert_eq!(err.code, ErrorCode::NoData);
}

#[tokio::test]
async fn wayback_jpeg_passthrough_sidecars_plan_read_array_dump_and_batch_dedup() {
    use gehi_core::engine::DateMatchPolicy;
    use gehi_core::provider::WaybackDownloadOptions;
    use gehi_core::raster::TiffIfdReader;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tile_hits = Arc::new(AtomicUsize::new(0));
    let jpeg_bytes = make_synthetic_jpeg(&RgbTile::solid(80, 140, 200), 90);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let config_body = serde_json::to_vec(&serde_json::json!({
        "500": {
            "itemTitle": "World Imagery (Wayback 2024-10-01)",
            "itemURL": format!("{base_url}/tile/500/{{level}}/{{row}}/{{col}}")
        }
    }))
    .unwrap();

    let hits_srv = Arc::clone(&tile_hits);
    let jpeg_srv = jpeg_bytes.clone();
    let cfg_srv = config_body.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_srv);
            let jpeg = jpeg_srv.clone();
            let cfg = cfg_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (ct, body) = if path == "/waybackconfig.json" {
                    ("application/json", cfg.as_slice())
                } else if path.starts_with("/tile/500/") {
                    hits.fetch_add(1, Ordering::Relaxed);
                    ("image/jpeg", jpeg.as_slice())
                } else {
                    let resp =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(body).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let cache = Arc::new(
        CacheManager::new(CacheConfig {
            dir: tmp.path().join("cache"),
            mode: CacheMode::Full,
            ..CacheConfig::default()
        })
        .unwrap(),
    );
    let egress = Arc::new(
        EgressPool::with_options(
            vec![EgressConfig::direct()],
            Duration::from_secs(10),
            1,
            true,
            true,
            None,
        )
        .unwrap(),
    );
    let client = WaybackClient::with_base_urls(
        egress,
        cache,
        format!("{base_url}/waybackconfig.json"),
        format!("{base_url}/tilemap"),
    );

    let aoi = Aoi::from_bbox(BBox::new(116.38, 39.90, 116.40, 39.92).unwrap());
    let z = 14u8;

    // 1. plan_download: ZERO tile HTTP requests!
    let plan = client
        .plan_download(&aoi, z, None, DateMatchPolicy::OnOrBefore, None, Some(100))
        .await
        .unwrap();
    assert_eq!(tile_hits.load(Ordering::Relaxed), 0);
    assert_eq!(plan.release_num, 500);
    assert_eq!(plan.crs, "EPSG:3857");
    assert!(plan.total_tiles > 0);
    assert_eq!(plan.cached_tiles, 0);
    assert_eq!(plan.network_tiles, plan.total_tiles);

    let releases = client.fetch_releases(false).await.unwrap();
    let rel = &releases[0];

    // 2. Native EPSG:3857 jpeg-passthrough with .tfw and provenance.json!
    let pt_path = tmp.path().join("wb_passthrough.tif");
    let pt_rep = client
        .download_geotiff_with_options(
            &aoi,
            z,
            rel,
            &pt_path,
            &WaybackDownloadOptions {
                jpeg_passthrough: true,
                world_file: true,
                write_provenance: true,
                overwrite: true,
                ..WaybackDownloadOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(pt_rep.effective_compression, "jpeg_passthrough");
    assert!(pt_rep.grid_snapped_to_tiles);
    assert_eq!(pt_rep.crs, "EPSG:3857");
    assert_eq!(pt_rep.width % 256, 0);
    assert_eq!(pt_rep.height % 256, 0);
    assert!(pt_rep.world_file_path.as_ref().is_some_and(|p| p.is_file()));
    assert!(pt_rep.provenance_path.as_ref().is_some_and(|p| p.is_file()));

    // Verify JPEG compression=7 and EPSG:3857 via TiffIfdReader
    let reader = TiffIfdReader::open(&pt_path).unwrap();
    assert_eq!(reader.compression, 7);
    assert_eq!(reader.epsg_code(), Some(3857));

    // After passthrough download, plan_download reports 100% cached_tiles!
    let plan_after = client
        .plan_download(&aoi, z, None, DateMatchPolicy::OnOrBefore, None, Some(100))
        .await
        .unwrap();
    assert_eq!(plan_after.cached_tiles, plan_after.total_tiles);
    assert_eq!(plan_after.network_tiles, 0);

    // 3. Decoded mode with preview_png auto-falls back from jpeg_passthrough -> deflate
    let dec_path = tmp.path().join("wb_preview.tif");
    let prev_path = tmp.path().join("wb_preview.png");
    let dec_rep = client
        .download_geotiff_with_options(
            &aoi,
            z,
            rel,
            &dec_path,
            &WaybackDownloadOptions {
                jpeg_passthrough: true,
                preview_png: Some(prev_path.clone()),
                preview_max_edge: 128,
                overwrite: true,
                ..WaybackDownloadOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(dec_rep.effective_compression, "deflate");
    assert!(!dec_rep.grid_snapped_to_tiles);
    assert!(prev_path.is_file());

    // 4. read_array returns native EPSG:3857 RGB buffer
    let arr_buf = client
        .read_array(&aoi, z, rel, false, false, 64 * 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(arr_buf.crs, "EPSG:3857");
    assert_eq!(arr_buf.bands, 3);
    assert_eq!(
        arr_buf.data.len(),
        (arr_buf.width as usize) * (arr_buf.height as usize) * 3
    );
    assert!((i32::from(arr_buf.data[0]) - 80).abs() <= 5);

    // 5. dump_tiles writes raw JPEGs + manifest.json
    let dump_dir = tmp.path().join("wb_dump");
    let dump_rep = client
        .dump_tiles(&aoi, z, rel, &dump_dir, None, true, Some(100))
        .await
        .unwrap();
    assert_eq!(dump_rep.written_tiles, plan.total_tiles);
    assert_eq!(dump_rep.missing_tiles, 0);
    assert!(dump_rep.manifest_path.as_ref().is_some_and(|p| p.is_file()));

    // 6. fetch_unique_tiles_map deduplicates duplicate (release, tile) pairs across tasks
    let tiles = aoi_to_xyz_tiles(&aoi, z).unwrap();
    let mut dup_reqs = Vec::new();
    for &t in &tiles {
        dup_reqs.push((rel.clone(), t));
        dup_reqs.push((rel.clone(), t));
    }
    let map = client
        .fetch_unique_tiles_map(&dup_reqs, false)
        .await
        .unwrap();
    assert_eq!(map.len(), tiles.len());

    server.abort();
}

#[tokio::test]
async fn wayback_block_tilemap_real_coverage_and_metadata_enrichment() {
    use gehi_core::engine::DateMatchPolicy;

    // Also verify block tilemap allowlist bounds
    assert!(
        validate_wayback_url(
            "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tilemap/22869/15/100/200/65/4"
        )
        .is_err()
    );
    assert!(
        validate_wayback_url(
            "https://wayback.maptiles.arcgis.com/arcgis/rest/services/World_Imagery/MapServer/tile/22869/15/100/200/4/4"
        )
        .is_err()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    // 2x2 tile grid at z=16 inside a single 128x128 ArcGIS bundle: x in [53952, 53953], y in [24800, 24801]
    let z = 16u8;
    let t00 = WaybackTile {
        z,
        x: 53952,
        y: 24800,
    };
    let t11 = WaybackTile {
        z,
        x: 53953,
        y: 24801,
    };
    let b00 = t00.wgs84_bounds();
    let b11 = t11.wgs84_bounds();
    let aoi = Aoi::from_bbox(BBox {
        west: b00.west + 0.0001,
        south: b11.south + 0.0001,
        east: b11.east - 0.0001,
        north: b00.north - 0.0001,
    });
    let aoi_tiles = aoi_to_xyz_tiles(&aoi, z).unwrap();
    assert_eq!(aoi_tiles.len(), 4);

    let block_hits = Arc::new(AtomicUsize::new(0));
    let single_hits = Arc::new(AtomicUsize::new(0));
    let meta_hits = Arc::new(AtomicUsize::new(0));
    let block_hits_srv = Arc::clone(&block_hits);
    let single_hits_srv = Arc::clone(&single_hits);
    let meta_hits_srv = Arc::clone(&meta_hits);
    let base_for_srv = base_url.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let bh = Arc::clone(&block_hits_srv);
            let sh = Arc::clone(&single_hits_srv);
            let mh = Arc::clone(&meta_hits_srv);
            let b_url = base_for_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let raw_target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let path = raw_target.split('?').next().unwrap_or(raw_target);

                let (status, body) = if path == "/waybackconfig.json" {
                    // 2 releases: r200 (2025-06-01, updates only left column = 2/4 tiles) and
                    // r100 (2023-01-15, base covering all 4/4 tiles).
                    let cfg = format!(
                        r#"{{
                          "200": {{
                            "itemTitle": "World Imagery (Wayback 2025-06-01)",
                            "itemURL": "{b_url}/tile/200/{{level}}/{{row}}/{{col}}",
                            "metadataLayerUrl": "{b_url}/meta/2025_r06/MapServer"
                          }},
                          "100": {{
                            "itemTitle": "World Imagery (Wayback 2023-01-15)",
                            "itemURL": "{b_url}/tile/100/{{level}}/{{row}}/{{col}}",
                            "metadataLayerUrl": "{b_url}/meta/2023_r01/MapServer"
                          }}
                        }}"#
                    );
                    ("200 OK", cfg.into_bytes())
                } else if path == "/tilemap/200/16/24800/53952/2/2" {
                    bh.fetch_add(1, Ordering::Relaxed);
                    // Left col (dx=0) changed at r200; right col (dx=1) still points to r100!
                    (
                        "200 OK",
                        br#"{"location":{"left":53952,"top":24800,"width":2,"height":2},"data":[1,1,1,1],"select":[200,100,200,100]}"#
                            .to_vec(),
                    )
                } else if path == "/tilemap/100/16/24800/53952/2/2" {
                    bh.fetch_add(1, Ordering::Relaxed);
                    (
                        "200 OK",
                        br#"{"location":{"left":53952,"top":24800,"width":2,"height":2},"data":[1,1,1,1],"select":[100,100,100,100]}"#
                            .to_vec(),
                    )
                } else if path.starts_with("/tilemap/200/16/") {
                    sh.fetch_add(1, Ordering::Relaxed);
                    ("200 OK", br#"{"data":[1],"select":[200]}"#.to_vec())
                } else if path.starts_with("/tilemap/100/16/") {
                    sh.fetch_add(1, Ordering::Relaxed);
                    ("200 OK", br#"{"data":[1],"select":[100]}"#.to_vec())
                } else if path == "/meta/2025_r06/MapServer/7/query" {
                    mh.fetch_add(1, Ordering::Relaxed);
                    (
                        "200 OK",
                        br#"{"features":[{"attributes":{"SRC_DATE":20260126,"SRC_RES":0.34,"SRC_ACC":8.47,"NICE_NAME":"Vivid Advanced","NICE_DESC":"Vantor","SRC_DESC":"LG06"}}]}"#
                            .to_vec(),
                    )
                } else {
                    ("404 Not Found", b"not found".to_vec())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let client = make_test_wayback_client(&tmp, &base_url);

    // 1. Verify AOI availability uses 2D block tilemap (zero 1x1 probes) and computes real coverage
    let avail = client
        .query_aoi_availability(&aoi, z, None, None)
        .await
        .unwrap();
    assert_eq!(avail.len(), 2);
    assert_eq!(block_hits.load(Ordering::Relaxed), 2);
    assert_eq!(single_hits.load(Ordering::Relaxed), 0);

    let r200 = avail.iter().find(|r| r.release_num == 200).unwrap();
    assert_eq!(r200.sampled_tiles, 4);
    assert_eq!(r200.changed_tiles, 2);
    assert!((r200.coverage_ratio - 0.5).abs() < 1e-6);

    let r100 = avail.iter().find(|r| r.release_num == 100).unwrap();
    assert_eq!(r100.sampled_tiles, 4);
    assert_eq!(r100.changed_tiles, 4);
    assert!((r100.coverage_ratio - 1.0).abs() < 1e-6);

    // 2. Verify identify_point_tile enriches copyright via metadataLayerUrl and caches in SQLite
    let cx = 0.5 * (b00.west + b00.east);
    let cy = 0.5 * (b00.south + b00.north);
    let id1 = client
        .identify_point_tile(
            cx,
            cy,
            z,
            Some(200),
            None,
            DateMatchPolicy::OnOrBefore,
            None,
        )
        .await
        .unwrap();
    let cp = id1.copyright.as_deref().unwrap_or("");
    assert!(cp.contains("Vantor / Vivid Advanced (LG06)"), "got: {cp}");
    assert!(cp.contains("captured 2026-01-26"), "got: {cp}");
    assert!(cp.contains("0.34m"), "got: {cp}");
    assert_eq!(meta_hits.load(Ordering::Relaxed), 1);

    // Second identify at same tile hits SQLite cache for metadata (zero extra HTTP requests!)
    let id2 = client
        .identify_point_tile(
            cx,
            cy,
            z,
            Some(200),
            None,
            DateMatchPolicy::OnOrBefore,
            None,
        )
        .await
        .unwrap();
    assert_eq!(id2.copyright, id1.copyright);
    assert_eq!(meta_hits.load(Ordering::Relaxed), 1);

    server.abort();
}
