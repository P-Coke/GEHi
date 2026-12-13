use flate2::Compression as FlateCompression;
use flate2::write::ZlibEncoder;
use gehi_core::provider::{WAYBACK_MAX_ZOOM, WaybackClient, WaybackTile};
use gehi_core::raster::{
    TILE_SIZE, encode_rgb_jpeg, encode_rgba_png_fast, inspect_jpeg_header, render_xyz_pixels_fast,
    validate_and_decode_jpeg,
};
use gehi_core::{
    Aoi, CacheConfig, CacheMode, DateMatchPolicy, EgressConfig, EngineConfig, GehiEngine,
    KeyholeTile, Keystream, PackedDate, RgbTile, XyzOutputFormat, XyzRenderOptions,
};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_gradient_rgb_tile(seed: u8) -> RgbTile {
    let mut data = vec![0u8; TILE_SIZE * TILE_SIZE * 3];
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let idx = (y * TILE_SIZE + x) * 3;
            data[idx] = ((x as u32 + u32::from(seed) * 17) & 0xFF) as u8;
            data[idx + 1] = ((y as u32 + u32::from(seed) * 31) & 0xFF) as u8;
            data[idx + 2] = (((x ^ y) as u32 + u32::from(seed) * 7) & 0xFF) as u8;
        }
    }
    RgbTile::new(data).unwrap()
}

fn reference_render_xyz_rgba(z: u8, x: u32, y: u32, tiles: &[(KeyholeTile, &RgbTile)]) -> Vec<u8> {
    let mut rgba = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
    let mut prepared: Vec<_> = tiles.iter().collect();
    prepared.sort_by_key(|(t, _)| std::cmp::Reverse(t.level));
    let scale = (1u64 << z) as f64;
    for py in 0..TILE_SIZE {
        let lat = (PI * (1.0 - 2.0 * (f64::from(y) + (py as f64 + 0.5) / 256.0) / scale))
            .sinh()
            .atan()
            .to_degrees();
        for px in 0..TILE_SIZE {
            let lon = ((f64::from(x) + (px as f64 + 0.5) / 256.0) / scale) * 360.0 - 180.0;
            let Some((tile, rgb)) = prepared.iter().find(|(t, _)| {
                let b = t.bounds();
                lon >= b.west && lon <= b.east && lat >= b.south && lat <= b.north
            }) else {
                continue;
            };
            let size = (1u64 << tile.level) as f64;
            let fx = (((lon + 180.0) / 360.0) * size - f64::from(tile.col)) * 256.0 - 0.5;
            let fy = (f64::from(tile.row) + 1.0 - ((lat + 180.0) / 360.0) * size) * 256.0 - 0.5;
            let ix = fx.floor();
            let iy = fy.floor();
            let tx = fx - ix;
            let ty = fy - iy;
            let x0 = ix.clamp(0.0, 255.0) as usize;
            let x1 = (ix + 1.0).clamp(0.0, 255.0) as usize;
            let y0 = iy.clamp(0.0, 255.0) as usize;
            let y1 = (iy + 1.0).clamp(0.0, 255.0) as usize;
            let dst = (py * TILE_SIZE + px) * 4;
            let src = rgb.as_slice();
            for c in 0..3 {
                let p00 = src[(y0 * TILE_SIZE + x0) * 3 + c] as f64;
                let p10 = src[(y0 * TILE_SIZE + x1) * 3 + c] as f64;
                let p01 = src[(y1 * TILE_SIZE + x0) * 3 + c] as f64;
                let p11 = src[(y1 * TILE_SIZE + x1) * 3 + c] as f64;
                let top = p00 * (1.0 - tx) + p10 * tx;
                let bot = p01 * (1.0 - tx) + p11 * tx;
                rgba[dst + c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
            rgba[dst + 3] = 255;
        }
    }
    rgba
}

#[test]
fn separable_fixed_point_reprojection_matches_reference_within_1_lsb() {
    let coarse = KeyholeTile::from_lon_lat(116.39, 39.91, 4).unwrap();
    let fine = KeyholeTile::from_lon_lat(116.39, 39.91, 5).unwrap();
    let rgb_coarse = make_gradient_rgb_tile(1);
    let rgb_fine = make_gradient_rgb_tile(7);

    let pairs = vec![(coarse, &rgb_coarse), (fine, &rgb_fine)];
    // Web Mercator tile covering Beijing at z=5 (x=26, y=12)
    let fast = render_xyz_pixels_fast(5, 26, 12, &pairs).unwrap();
    let fast_rgba = fast.to_rgba();
    let ref_rgba = reference_render_xyz_rgba(5, 26, 12, &pairs);

    assert_eq!(fast_rgba.len(), ref_rgba.len());
    let mut max_diff = 0u8;
    for (a, b) in fast_rgba.iter().zip(ref_rgba.iter()) {
        max_diff = max_diff.max(a.abs_diff(*b));
    }
    assert!(
        max_diff <= 1,
        "Separable fixed-point reprojection diverged by {max_diff} LSB (expected <= 1)"
    );
}

#[test]
fn turbojpeg_simd_and_fast_png_roundtrip_and_speed() {
    let rgb = make_gradient_rgb_tile(3);
    let started = Instant::now();
    let iters = 50usize;
    let mut last_jpeg = Vec::new();
    for _ in 0..iters {
        last_jpeg = encode_rgb_jpeg(rgb.as_slice(), 256, 256, 88).unwrap();
    }
    let avg_us = started.elapsed().as_micros() / iters as u128;
    eprintln!(
        "TurboJPEG SIMD 256x256 encode: {} bytes, avg {} us/tile",
        last_jpeg.len(),
        avg_us
    );
    assert!(last_jpeg.starts_with(&[0xFF, 0xD8]));
    assert!(last_jpeg.ends_with(&[0xFF, 0xD9]));
    let decoded = validate_and_decode_jpeg(&last_jpeg).unwrap();
    assert_eq!(decoded.as_slice().len(), TILE_SIZE * TILE_SIZE * 3);

    let mut rgba = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
    for (dst, src) in rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(rgb.as_slice().as_chunks::<3>().0.iter())
    {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 200;
    }
    let png_bytes = encode_rgba_png_fast(&rgba, 256, 256).unwrap();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
}

// ---------------------------------------------------------------------------
// Minimal Mock Keyhole + Wayback Server Harness for Interactive API Tests
// ---------------------------------------------------------------------------

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn push_varint_field(field: u32, val: u64, out: &mut Vec<u8>) {
    encode_varint((field as u64) << 3, out);
    encode_varint(val, out);
}

fn push_bytes_field(field: u32, data: &[u8], out: &mut Vec<u8>) {
    encode_varint(((field as u64) << 3) | 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn push_group_field(field: u32, inner: &[u8], out: &mut Vec<u8>) {
    encode_varint(((field as u64) << 3) | 3, out);
    out.extend_from_slice(inner);
    encode_varint(((field as u64) << 3) | 4, out);
}

fn pack_zlib(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0x7468_deadu32.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    let mut enc = ZlibEncoder::new(Vec::new(), FlateCompression::default());
    enc.write_all(data).unwrap();
    out.extend_from_slice(&enc.finish().unwrap());
    out
}

fn encrypt(ks: &Keystream, plain: &[u8]) -> Vec<u8> {
    let mut buf = plain.to_vec();
    ks.decrypt_in_place(&mut buf);
    buf
}

fn build_mock_dbroot(key: &[u8], version: u32, providers: &[(u32, &str)]) -> Vec<u8> {
    let ks = Keystream::from_key(key).unwrap();
    let mut ver_proto = Vec::new();
    push_varint_field(1, u64::from(version), &mut ver_proto);
    let mut root = Vec::new();
    push_bytes_field(13, &ver_proto, &mut root);
    for &(id, name) in providers {
        let mut copy = Vec::new();
        push_bytes_field(2, name.as_bytes(), &mut copy);
        let mut prov = Vec::new();
        push_varint_field(1, u64::from(id), &mut prov);
        push_bytes_field(2, &copy, &mut prov);
        push_bytes_field(3, &prov, &mut root);
    }
    let enc = encrypt(&ks, &pack_zlib(&root));
    let mut out = Vec::new();
    push_bytes_field(2, key, &mut out);
    push_bytes_field(3, &enc, &mut out);
    out
}

type MockNodeTuple<'a> = (&'a str, u32, u32, Vec<(PackedDate, u32, u32)>);

fn build_mock_packet(ks: &Keystream, packet_epoch: u32, nodes: &[MockNodeTuple<'_>]) -> Vec<u8> {
    let mut pkt = Vec::new();
    push_varint_field(1, u64::from(packet_epoch), &mut pkt);
    for (path, cache_epoch, default_epoch, dated) in nodes {
        let subindex = KeyholeTile::subindex(path).unwrap();
        let mut node_proto = Vec::new();
        if *cache_epoch > 0 {
            push_varint_field(2, u64::from(*cache_epoch), &mut node_proto);
        }
        if *default_epoch > 0 {
            let mut layer = Vec::new();
            push_varint_field(1, 0, &mut layer); // LAYER_TYPE_IMAGERY == 0
            push_varint_field(2, u64::from(*default_epoch), &mut layer);
            push_bytes_field(3, &layer, &mut node_proto);
        }
        if !dated.is_empty() {
            let mut dates_layer = Vec::new();
            for &(d, ep, prov) in dated {
                let mut item = Vec::new();
                push_varint_field(1, u64::from(d.0), &mut item);
                push_varint_field(2, u64::from(ep), &mut item);
                push_varint_field(3, u64::from(prov), &mut item);
                push_bytes_field(1, &item, &mut dates_layer);
            }
            let mut layer = Vec::new();
            push_varint_field(1, 3, &mut layer); // LAYER_TYPE_IMAGERY_HISTORY == 3
            push_bytes_field(4, &dates_layer, &mut layer);
            push_bytes_field(3, &layer, &mut node_proto);
        }
        let mut sparse = Vec::new();
        push_varint_field(3, u64::from(subindex), &mut sparse);
        push_bytes_field(4, &node_proto, &mut sparse);
        push_group_field(2, &sparse, &mut pkt);
    }
    encrypt(ks, &pack_zlib(&pkt))
}

async fn spawn_mock_http(
    routes: Arc<HashMap<String, Vec<u8>>>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let routes_c = Arc::clone(&routes);
            let hits_req = Arc::clone(&hits_c);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                hits_req.fetch_add(1, Ordering::Relaxed);
                let resp = if let Some(body) = routes_c.get(target) {
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                } else {
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                };
                let _ = sock.write_all(&resp).await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), hits, handle)
}

#[tokio::test]
async fn interactive_default_layer_fallback_identify_qa_and_patch() {
    let key: Vec<u8> = (0..1024).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
    let ks = Keystream::from_key(&key).unwrap();
    let d_2024 = PackedDate::from_ymd(2024, 6, 15).unwrap();

    // Tile at z=2 covering lon [0, 90], lat [0, 90] is "03"
    let tile_hist = KeyholeTile::from_lon_lat(45.0, 45.0, 2).unwrap();
    // Adjacent tile at z=2 covering lon [90, 180], lat [0, 90] has ONLY default_imagery_epoch (no dated_tiles)
    let tile_ocean = KeyholeTile::from_lon_lat(135.0, 45.0, 2).unwrap();

    let jpg_hist = encode_rgb_jpeg(RgbTile::solid(200, 40, 40).as_slice(), 256, 256, 90).unwrap();
    let jpg_ocean = encode_rgb_jpeg(RgbTile::solid(20, 60, 180).as_slice(), 256, 256, 90).unwrap();

    let mut routes = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".to_owned(),
        build_mock_dbroot(&key, 5, &[(101, "Maxar Technologies")]),
    );
    routes.insert(
        "/flatfile?db=tm&qp-0-q.5".to_owned(),
        build_mock_packet(
            &ks,
            5,
            &[
                (&tile_hist.path, 0, 50, vec![(d_2024, 77, 101)]),
                (&tile_ocean.path, 0, 88, vec![]),
            ],
        ),
    );
    routes.insert(
        format!(
            "/flatfile?db=tm&f1-{}-i.77-{}",
            tile_hist.path,
            d_2024.to_hex()
        ),
        encrypt(&ks, &jpg_hist),
    );
    routes.insert(
        format!("/flatfile?f1-{}-i.88", tile_ocean.path),
        encrypt(&ks, &jpg_ocean),
    );

    let (base_url, _hits, srv) = spawn_mock_http(Arc::new(routes)).await;
    let tmp = TempDir::new().unwrap();
    let cfg = EngineConfig {
        cache: CacheConfig {
            dir: tmp.path().to_path_buf(),
            mode: CacheMode::Full,
            ..CacheConfig::default()
        },
        egresses: vec![EgressConfig::direct()],
        allow_custom_hosts: true,
        base_url_override: Some(base_url),
        disable_system_proxy: true,
        l1_decoded_tile_mb: 32,
        ..EngineConfig::default()
    };
    let engine = GehiEngine::new(cfg).unwrap();

    // 1. Default layer fallback prevents black ocean tile in OnOrBefore mode:
    // Web Mercator (z=2, x=3, y=1) covers lon [90, 180], lat [0, 66.5] -> tile_ocean
    let opts = XyzRenderOptions {
        target_date: Some(d_2024),
        match_policy: DateMatchPolicy::OnOrBefore,
        allow_default_layer_fallback: true,
        output_format: XyzOutputFormat::Auto,
        ..XyzRenderOptions::default()
    };
    let ocean_tile = engine
        .render_xyz_tile_with_options(2, 3, 1, &opts)
        .await
        .unwrap();
    assert_eq!(ocean_tile.content_type, "image/jpeg");
    assert!(ocean_tile.used_default_layer);
    assert!(!ocean_tile.has_transparency);

    // 2. Exact mode on ocean tile does NOT fall back to default layer -> transparent PNG
    let exact_opts = XyzRenderOptions {
        target_date: Some(d_2024),
        match_policy: DateMatchPolicy::Exact,
        allow_default_layer_fallback: true,
        output_format: XyzOutputFormat::Auto,
        ..XyzRenderOptions::default()
    };
    let ocean_exact = engine
        .render_xyz_tile_with_options(2, 3, 1, &exact_opts)
        .await
        .unwrap();
    assert_eq!(ocean_exact.content_type, "image/png");
    assert!(ocean_exact.has_transparency);

    // 3. Identify on historical tile returns exact date, copyright, and available_dates
    let ident = engine
        .identify_point_tile(45.0, 45.0, 2, &opts)
        .await
        .unwrap();
    assert!(ident.found);
    assert_eq!(ident.actual_date.as_deref(), Some("2024-06-15"));
    assert_eq!(ident.copyright.as_deref(), Some("Maxar Technologies"));
    assert_eq!(ident.available_dates, vec!["2024-06-15".to_owned()]);
    assert!(!ident.is_default_layer);

    // 4. QA viewport inspection covers both tiles and flags default layer accurately
    let qa = engine
        .inspect_viewport_tiles(
            &Aoi::from_bbox(gehi_core::BBox::new(10.0, 10.0, 150.0, 60.0).unwrap()),
            2,
            &opts,
            None,
        )
        .await
        .unwrap();
    assert_eq!(qa.total_tiles, 2);
    assert_eq!(qa.resolved_tiles, 2);
    assert_eq!(qa.default_layer_tiles, 1);

    // 5. Point patch rendering for filmstrip succeeds with TurboJPEG SIMD
    let patch = engine
        .render_point_patch(45.0, 45.0, 2, 128, &opts)
        .await
        .unwrap();
    assert_eq!(patch.width, 128);
    assert_eq!(patch.height, 128);
    assert_eq!(patch.content_type, "image/jpeg");
    assert_eq!(patch.actual_dates, vec!["2024-06-15".to_owned()]);

    // 6. HiDPI 512x512 XYZ tile rendering produces a valid 512x512 TurboJPEG SIMD image
    let opts_512 = XyzRenderOptions {
        tile_size: 512,
        ..opts.clone()
    };
    let tile_512 = engine
        .render_xyz_tile_with_options(2, 3, 1, &opts_512)
        .await
        .unwrap();
    assert_eq!(tile_512.width, 512);
    assert_eq!(tile_512.height, 512);
    assert_eq!(tile_512.content_type, "image/jpeg");
    let hdr_512 = inspect_jpeg_header(&tile_512.bytes).unwrap();
    assert_eq!((hdr_512.width, hdr_512.height), (512, 512));

    // Invalid tile_size is rejected cleanly
    let bad_opts = XyzRenderOptions {
        tile_size: 128,
        ..opts.clone()
    };
    assert!(
        engine
            .render_xyz_tile_with_options(2, 3, 1, &bad_opts)
            .await
            .is_err()
    );

    // Decoded RGB L1 cache should have entries populated
    engine.flush().await.unwrap();
    let (decoded_entries, _) = engine.decoded_tile_cache_stats();
    assert!(decoded_entries >= 1);

    srv.abort();
}

#[tokio::test]
async fn wayback_passthrough_identify_and_patch() {
    let raw_jpg = encode_rgb_jpeg(RgbTile::solid(50, 160, 90).as_slice(), 256, 256, 90).unwrap();
    let mut routes = HashMap::new();
    let tile = WaybackTile::from_lon_lat(116.39, 39.91, 4).unwrap();
    routes.insert(
        format!("/tiles/64776/{}/{}/{}", tile.z, tile.y, tile.x),
        raw_jpg.clone(),
    );
    // Populate all 4 z+1 child quadrants so tile_size=512 stitches a full 512x512 JPEG
    for dy in 0..2 {
        for dx in 0..2 {
            routes.insert(
                format!(
                    "/tiles/64776/{}/{}/{}",
                    tile.z + 1,
                    tile.y * 2 + dy,
                    tile.x * 2 + dx
                ),
                raw_jpg.clone(),
            );
        }
    }
    routes.insert(
        format!("/tilemap/64776/{}/{}/{}", tile.z, tile.y, tile.x),
        br#"{"data":[1],"select":[64776]}"#.to_vec(),
    );

    let (base_url, _hits, srv) = spawn_mock_http(Arc::new(routes)).await;

    // Second tiny server for waybackconfig.json referencing the tile server URL
    let cfg_json = serde_json::json!({
        "64776": {
            "itemTitle": "World Imagery (Wayback 2024-05-09)",
            "itemURL": format!("{base_url}/tiles/64776/{{level}}/{{row}}/{{col}}")
        }
    })
    .to_string()
    .into_bytes();
    let mut cfg_routes = HashMap::new();
    cfg_routes.insert("/waybackconfig.json".to_owned(), cfg_json);
    let (cfg_base, _chits, cfg_srv) = spawn_mock_http(Arc::new(cfg_routes)).await;

    let tmp = TempDir::new().unwrap();
    let engine = GehiEngine::new(EngineConfig {
        cache: CacheConfig {
            dir: tmp.path().to_path_buf(),
            mode: CacheMode::Full,
            ..CacheConfig::default()
        },
        egresses: vec![EgressConfig::direct()],
        allow_custom_hosts: true,
        disable_system_proxy: true,
        ..EngineConfig::default()
    })
    .unwrap();
    let wb = WaybackClient::with_base_urls(
        engine.egress_pool(),
        engine.cache_manager(),
        format!("{cfg_base}/waybackconfig.json"),
        format!("{base_url}/tilemap"),
    );

    // Byte-exact zero-decode passthrough for Auto/JPEG!
    let encoded = wb
        .fetch_xyz_tile_for_query(
            None,
            None,
            DateMatchPolicy::OnOrBefore,
            None,
            tile.z,
            tile.x,
            tile.y,
        )
        .await
        .unwrap();
    assert_eq!(encoded.content_type, "image/jpeg");
    assert_eq!(encoded.bytes, raw_jpg);

    // 256x256 Wayback explicitly requesting PNG must transcode to real PNG (not return JPEG).
    let wb_query = gehi_core::provider::WaybackTileQuery {
        release_num: Some(64776),
        target_date: None,
        match_policy: DateMatchPolicy::OnOrBefore,
        max_date_diff_days: None,
    };
    let encoded_png = wb
        .fetch_xyz_tile_with_query(&wb_query, tile, 256, XyzOutputFormat::Png, 88)
        .await
        .unwrap();
    assert_eq!(encoded_png.content_type, "image/png");
    assert_eq!(encoded_png.width, 256);
    assert_eq!(encoded_png.height, 256);
    assert!(
        encoded_png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "expected PNG magic bytes for 256px Wayback .png request"
    );

    // plan_download_with_query honors explicit release_num instead of falling back to latest.
    let plan = wb
        .plan_download_with_query(
            &gehi_core::Aoi::from_bbox(gehi_core::BBox::new(116.38, 39.90, 116.40, 39.92).unwrap()),
            4,
            &wb_query,
            None,
        )
        .await
        .unwrap();
    assert_eq!(plan.release_num, 64776);

    // 512x512 Wayback mode stitches 2x2 child tiles at z+1 via TurboJPEG SIMD
    let encoded_512 = wb
        .fetch_xyz_tile_sized(
            Some(64776),
            None,
            DateMatchPolicy::OnOrBefore,
            None,
            tile.z,
            tile.x,
            tile.y,
            512,
            XyzOutputFormat::Auto,
            88,
        )
        .await
        .unwrap();
    assert_eq!(encoded_512.width, 512);
    assert_eq!(encoded_512.height, 512);
    assert_eq!(encoded_512.content_type, "image/jpeg");
    assert_eq!(encoded_512.source_tiles, 4);
    let hdr_wb512 = inspect_jpeg_header(&encoded_512.bytes).unwrap();
    assert_eq!((hdr_wb512.width, hdr_wb512.height), (512, 512));

    let ident = wb
        .identify_point_tile(
            116.39,
            39.91,
            4,
            None,
            None,
            DateMatchPolicy::OnOrBefore,
            None,
        )
        .await
        .unwrap();
    assert!(ident.found);
    assert_eq!(ident.release_num, Some(64776));
    assert_eq!(ident.actual_date.as_deref(), Some("2024-05-09"));
    assert!(ident.got_level.unwrap() <= WAYBACK_MAX_ZOOM);

    let patch = wb
        .render_point_patch(
            116.39,
            39.91,
            4,
            128,
            Some(64776),
            None,
            DateMatchPolicy::OnOrBefore,
            None,
            XyzOutputFormat::Jpeg,
            88,
        )
        .await
        .unwrap();
    assert_eq!(patch.width, 128);
    assert_eq!(patch.content_type, "image/jpeg");

    srv.abort();
    cfg_srv.abort();
}
