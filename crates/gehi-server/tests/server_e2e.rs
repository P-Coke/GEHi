use flate2::Compression as FlateCompression;
use flate2::write::ZlibEncoder;
use gehi_core::provider::WaybackTile;
use gehi_core::raster::{encode_rgb_jpeg, inspect_jpeg_header};
use gehi_core::{
    CacheConfig, CacheMode, EgressConfig, EngineConfig, KeyholeTile, Keystream, PackedDate, RgbTile,
};
use gehi_server::{API_VERSION, PriorityGate, ServerConfig, ViewportTracker, bind_server};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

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

type MockNodeTuple<'a> = (&'a str, u32, Vec<(PackedDate, u32, u32)>);

fn build_mock_packet(ks: &Keystream, packet_epoch: u32, nodes: &[MockNodeTuple<'_>]) -> Vec<u8> {
    let mut pkt = Vec::new();
    push_varint_field(1, u64::from(packet_epoch), &mut pkt);
    for (path, default_epoch, dated) in nodes {
        let subindex = KeyholeTile::subindex(path).unwrap();
        let mut node_proto = Vec::new();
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

async fn spawn_mock_upstream(
    routes: Arc<HashMap<String, Vec<u8>>>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let tile_hits = Arc::new(AtomicUsize::new(0));
    let tile_hits_c = Arc::clone(&tile_hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let routes_c = Arc::clone(&routes);
            let hits_req = Arc::clone(&tile_hits_c);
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
                if target.contains("f1-") {
                    hits_req.fetch_add(1, Ordering::Relaxed);
                }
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
    (format!("http://127.0.0.1:{port}"), tile_hits, handle)
}

#[tokio::test]
async fn server_e2e_auth_singleflight_tiles_meta_and_jobs() {
    let key: Vec<u8> = (0..1024).map(|i| ((i * 11 + 5) & 0xFF) as u8).collect();
    let ks = Keystream::from_key(&key).unwrap();
    let d_2024 = PackedDate::from_ymd(2024, 9, 1).unwrap();
    let kh_tile = KeyholeTile::from_lon_lat(45.0, 45.0, 2).unwrap();
    let wb_tile = WaybackTile::from_lon_lat(45.0, 45.0, 2).unwrap();

    let jpg_google = encode_rgb_jpeg(RgbTile::solid(180, 90, 40).as_slice(), 256, 256, 90).unwrap();
    let jpg_wb = encode_rgb_jpeg(RgbTile::solid(40, 160, 120).as_slice(), 256, 256, 90).unwrap();

    let mut routes = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".to_owned(),
        build_mock_dbroot(&key, 9, &[(202, "Airbus DS")]),
    );
    routes.insert(
        "/flatfile?db=tm&qp-0-q.9".to_owned(),
        build_mock_packet(&ks, 9, &[(&kh_tile.path, 9, vec![(d_2024, 33, 202)])]),
    );
    routes.insert(
        format!("/flatfile?f1-{}-i.9", kh_tile.path),
        encrypt(&ks, &jpg_google),
    );
    routes.insert(
        format!(
            "/flatfile?db=tm&f1-{}-i.33-{}",
            kh_tile.path,
            d_2024.to_hex()
        ),
        encrypt(&ks, &jpg_google),
    );
    routes.insert(
        format!("/wb-tiles/70001/{}/{}/{}", wb_tile.z, wb_tile.y, wb_tile.x),
        jpg_wb.clone(),
    );
    routes.insert(
        format!("/tilemap/70001/{}/{}/{}", wb_tile.z, wb_tile.y, wb_tile.x),
        br#"{"data":[1],"select":[70001]}"#.to_vec(),
    );
    let (upstream, tile_hits, upstream_srv) = spawn_mock_upstream(Arc::new(routes)).await;

    let mut cfg_routes = HashMap::new();
    cfg_routes.insert(
        "/waybackconfig.json".to_owned(),
        serde_json::json!({
            "70001": {
                "itemTitle": "World Imagery (Wayback 2024-08-15)",
                "itemURL": format!("{upstream}/wb-tiles/70001/{{level}}/{{row}}/{{col}}")
            }
        })
        .to_string()
        .into_bytes(),
    );
    let (cfg_upstream, _, cfg_srv) = spawn_mock_upstream(Arc::new(cfg_routes)).await;

    let tmp = TempDir::new().unwrap();
    let token = "test-secret-token-123".to_owned();
    let bound = bind_server(ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        auth_token: Some(token.clone()),
        engine_config: EngineConfig {
            cache: CacheConfig {
                dir: tmp.path().join("cache"),
                mode: CacheMode::Full,
                ..CacheConfig::default()
            },
            egresses: vec![EgressConfig::direct()],
            allow_custom_hosts: true,
            base_url_override: Some(upstream.clone()),
            disable_system_proxy: true,
            l1_decoded_tile_mb: 32,
            ..EngineConfig::default()
        },
        l1_rendered_mb: 64,
        default_jpeg_quality: 88,
        wayback_config_url: Some(format!("{cfg_upstream}/waybackconfig.json")),
        wayback_tilemap_base_url: Some(format!("{upstream}/tilemap")),
        prewarm: false,
    })
    .await
    .unwrap();

    let base = bound.handshake.url.clone();
    assert_eq!(bound.handshake.api_version, API_VERSION);
    let (tx_stop, rx_stop) = oneshot::channel::<()>();
    let srv_handle = tokio::spawn(async move {
        let _ = bound
            .serve_with_shutdown(async move {
                let _ = rx_stop.await;
            })
            .await;
    });

    let http = wreq::Client::builder().no_proxy().build().unwrap();

    // 1. Auth enforcement: missing token -> 401
    let unauth = http.get(format!("{base}/api/health")).send().await.unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // 2. Valid header token -> 200
    let health_bytes = http
        .get(format!("{base}/api/health"))
        .header("X-GEHi-Token", &token)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let health: serde_json::Value = serde_json::from_slice(&health_bytes).unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["api_version"], API_VERSION);

    // 3. Single-Flight concurrency test: 16 simultaneous identical Google XYZ requests -> 1 upstream fetch!
    let tile_url = format!("{base}/tiles/google/2024-09-01/2/2/1.auto?token={token}");
    let mut futs = Vec::new();
    for _ in 0..16 {
        let c = http.clone();
        let u = tile_url.clone();
        futs.push(tokio::spawn(async move {
            let r = c.get(&u).send().await.unwrap();
            assert_eq!(r.status().as_u16(), 200);
            assert_eq!(r.headers().get("content-type").unwrap(), "image/jpeg");
            assert!(
                r.headers()
                    .get("cache-control")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .contains("immutable")
            );
            r.bytes().await.unwrap()
        }));
    }
    for f in futs {
        let b = f.await.unwrap();
        assert!(b.starts_with(&[0xFF, 0xD8]));
    }
    assert_eq!(
        tile_hits.load(Ordering::Relaxed),
        1,
        "Expected Single-Flight to coalesce 16 concurrent tile requests into 1 upstream fetch"
    );

    // Second request hits rendered L1 cache
    let hit_resp = http.get(&tile_url).send().await.unwrap();
    assert_eq!(hit_resp.headers().get("x-gehi-cache").unwrap(), "HIT");
    assert_eq!(hit_resp.headers().get("x-gehi-tile-size").unwrap(), "256");

    // 3b. HiDPI ?tile_size=512 produces a 512x512 JPEG tile (and rejects unsupported sizes with 400)
    let tile_512_resp = http
        .get(format!(
            "{base}/tiles/google/2024-09-01/2/2/1.auto?tile_size=512&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(tile_512_resp.status().as_u16(), 200);
    assert_eq!(
        tile_512_resp.headers().get("x-gehi-tile-size").unwrap(),
        "512"
    );
    let bytes_512 = tile_512_resp.bytes().await.unwrap();
    let hdr_512 = inspect_jpeg_header(&bytes_512).unwrap();
    assert_eq!((hdr_512.width, hdr_512.height), (512, 512));

    let bad_size_resp = http
        .get(format!(
            "{base}/tiles/google/2024-09-01/2/2/1.auto?tile_size=128&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_size_resp.status().as_u16(), 400);

    // 4. Wayback zero-decode passthrough
    let wb_resp = http
        .get(format!(
            "{base}/tiles/wayback/latest/2/{}/{}.jpg?token={token}",
            wb_tile.x, wb_tile.y
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(wb_resp.status().as_u16(), 200);
    assert_eq!(wb_resp.bytes().await.unwrap().as_ref(), jpg_wb.as_slice());

    // 5. Dual-source /api/dates merged timeline
    let dates_bytes = http
        .get(format!(
            "{base}/api/dates?bbox=10,10,80,60&z=2&source=all&token={token}"
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let dates_json: serde_json::Value = serde_json::from_slice(&dates_bytes).unwrap();
    let timeline = dates_json["timeline"].as_array().unwrap();
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0]["source"], "wayback");
    assert_eq!(timeline[1]["source"], "google");

    // 6. /api/identify + /api/qa-grid + /api/filmstrip/tile
    let ident_bytes = http
        .get(format!(
            "{base}/api/identify?lon=45&lat=45&z=2&source=google&date=2024-09-01&token={token}"
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let ident_json: serde_json::Value = serde_json::from_slice(&ident_bytes).unwrap();
    assert_eq!(ident_json["identify"]["copyright"], "Airbus DS");
    assert_eq!(ident_json["identify"]["actual_date"], "2024-09-01");

    let qa_bytes = http
        .get(format!(
            "{base}/api/qa-grid?bbox=10,10,80,60&z=2&source=google&date=2024-09-01&token={token}"
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let qa_json: serde_json::Value = serde_json::from_slice(&qa_bytes).unwrap();
    assert_eq!(qa_json["qa_grid"]["resolved_tiles"], 1);

    let patch_resp = http
        .get(format!(
            "{base}/api/filmstrip/tile?lon=45&lat=45&z=2&source=google&date=2024-09-01&size=128&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status().as_u16(), 200);
    assert_eq!(
        patch_resp.headers().get("content-type").unwrap(),
        "image/jpeg"
    );

    // 7. Background download job + poll completion + metrics
    let out_tif = tmp.path().join("export_test.tif");
    let job_body = serde_json::to_vec(&serde_json::json!({
        "bbox": "10,10,80,60",
        "zoom": 2,
        "date": "2024-09-01",
        "out_path": out_tif,
        "overwrite": true
    }))
    .unwrap();
    let job_bytes = http
        .post(format!("{base}/api/jobs/download?token={token}"))
        .header("content-type", "application/json")
        .body(job_body)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let job_resp: serde_json::Value = serde_json::from_slice(&job_bytes).unwrap();
    let job_id = job_resp["job_id"].as_str().unwrap().to_owned();
    let mut done = false;
    for _ in 0..40 {
        let snap_bytes = http
            .get(format!("{base}/api/jobs/{job_id}?token={token}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let snap: serde_json::Value = serde_json::from_slice(&snap_bytes).unwrap();
        if snap["job"]["status"] == "completed" {
            done = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(done, "Expected download job to complete");
    assert!(out_tif.exists());

    let metrics_bytes = http
        .get(format!("{base}/api/metrics?token={token}"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let metrics: serde_json::Value = serde_json::from_slice(&metrics_bytes).unwrap();
    assert!(metrics["server"]["tile_l1_hits"].as_u64().unwrap() >= 1);

    // 8. POST /api/viewport + upgraded joint-BFS center-spiral POST /api/prefetch
    let vp_body = serde_json::to_vec(&serde_json::json!({
        "center_lon": 45.0,
        "center_lat": 45.0,
        "zoom": 2
    }))
    .unwrap();
    let vp_bytes = http
        .post(format!("{base}/api/viewport?token={token}"))
        .header("content-type", "application/json")
        .body(vp_body)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let vp_json: serde_json::Value = serde_json::from_slice(&vp_bytes).unwrap();
    assert_eq!(vp_json["ok"], true);
    assert_eq!(vp_json["viewport"]["gen"], 1);

    // Prefetch a fresh format (`png`) with joint BFS + neighbor ring so we can verify L1 warm-up.
    let pf_body = serde_json::to_vec(&serde_json::json!({
        "bbox": "10,10,80,60",
        "z": 2,
        "source": "google",
        "dates": ["2024-09-01"],
        "format": "png",
        "tile_size": 512,
        "prefetch_neighbor_packets": true
    }))
    .unwrap();
    let pf_resp = http
        .post(format!("{base}/api/prefetch?token={token}"))
        .header("content-type", "application/json")
        .body(pf_body)
        .send()
        .await
        .unwrap();
    assert_eq!(pf_resp.status().as_u16(), 202);
    let pf_json: serde_json::Value =
        serde_json::from_slice(&pf_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(pf_json["joint_bfs_scheduled"], true);
    assert_eq!(pf_json["neighbor_packets"], true);
    assert!(pf_json["scheduled_tiles"].as_u64().unwrap() >= 1);

    // Wait briefly for spiral prefetch to warm the 512px PNG tile into L1 cache.
    let mut warmed_hit = false;
    for _ in 0..40 {
        let m_bytes = http
            .get(format!("{base}/api/metrics?token={token}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let m: serde_json::Value = serde_json::from_slice(&m_bytes).unwrap();
        if m["server"]["prefetch_tiles_warmed"].as_u64().unwrap_or(0) >= 1 {
            warmed_hit = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(warmed_hit, "Expected spiral prefetch to warm L1 tile");

    let warmed_resp = http
        .get(format!(
            "{base}/tiles/google/2024-09-01/2/2/1.png?tile_size=512&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(warmed_resp.status().as_u16(), 200);
    assert_eq!(warmed_resp.headers().get("x-gehi-cache").unwrap(), "HIT");

    // 9. OGC WMTS 1.0.0 capabilities endpoint (auth-gated, 512px + 256px matrices, param forwarding)
    let wmts_unauth = http
        .get(format!(
            "{base}/wmts/google/2024-09-01/WMTSCapabilities.xml"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(wmts_unauth.status().as_u16(), 401);

    let wmts_resp = http
        .get(format!(
            "{base}/wmts/google/2024-09-01/WMTSCapabilities.xml?policy=on_or_before&fallback=6&quality=90&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(wmts_resp.status().as_u16(), 200);
    assert!(
        wmts_resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/xml")
    );
    let wmts_xml = String::from_utf8(wmts_resp.bytes().await.unwrap().to_vec()).unwrap();
    assert!(wmts_xml.contains("<ows:Identifier>GoogleMapsCompatible512</ows:Identifier>"));
    assert!(wmts_xml.contains("<ows:Identifier>GoogleMapsCompatible</ows:Identifier>"));
    assert!(wmts_xml.contains("<TileWidth>512</TileWidth>"));
    assert!(wmts_xml.contains("<ScaleDenominator>279541132.0143589</ScaleDenominator>"));
    assert!(wmts_xml.contains("<ScaleDenominator>559082264.0287178</ScaleDenominator>"));
    assert!(wmts_xml.contains(&format!(
        "tile_size=512&amp;policy=on_or_before&amp;fallback=6&amp;quality=90&amp;token={token}"
    )));
    // Spoofed X-Forwarded-Proto must NEVER be reflected into WMTS capabilities XML
    let wmts_spoof = http
        .get(format!(
            "{base}/wmts/google/2024-09-01/WMTSCapabilities.xml"
        ))
        .header("X-GEHi-Token", &token)
        .header("X-Forwarded-Proto", "https")
        .send()
        .await
        .unwrap();
    assert_eq!(wmts_spoof.status().as_u16(), 200);
    let wmts_spoof_xml = String::from_utf8(wmts_spoof.bytes().await.unwrap().to_vec()).unwrap();
    assert!(
        wmts_spoof_xml.contains(&format!("template=\"{base}/tiles/google/")),
        "WMTS must anchor ResourceURL to bound_origin ({base}), not reflected headers"
    );
    assert!(
        !wmts_spoof_xml.contains("template=\"https://"),
        "WMTS must not reflect X-Forwarded-Proto"
    );

    // 10. L1 cache key isolation for `default_fallback=true` vs `default_fallback=false`
    let df_true = http
        .get(format!(
            "{base}/tiles/google/1990-01-01/2/2/1.png?policy=on_or_before&default_fallback=true"
        ))
        .header("X-GEHi-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(df_true.status().as_u16(), 200);
    assert_eq!(df_true.headers().get("x-gehi-cache").unwrap(), "MISS");
    assert_eq!(
        df_true.headers().get("x-gehi-default-layer").unwrap(),
        "true"
    );

    let df_false = http
        .get(format!(
            "{base}/tiles/google/1990-01-01/2/2/1.png?policy=on_or_before&default_fallback=false"
        ))
        .header("X-GEHi-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(df_false.status().as_u16(), 200);
    assert_eq!(
        df_false.headers().get("x-gehi-cache").unwrap(),
        "MISS",
        "default_fallback=false must NOT hit the default_fallback=true L1 cache entry"
    );
    assert_eq!(
        df_false.headers().get("x-gehi-default-layer").unwrap(),
        "false"
    );

    // 11. Wayback 256px explicit `.png` returns real PNG bytes (not JPEG passthrough)
    let wb_png = http
        .get(format!(
            "{base}/tiles/wayback/r70001/2/{}/{}.png",
            wb_tile.x, wb_tile.y
        ))
        .header("X-GEHi-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(wb_png.status().as_u16(), 200);
    assert_eq!(wb_png.headers().get("content-type").unwrap(), "image/png");
    let wb_png_bytes = wb_png.bytes().await.unwrap();
    assert!(wb_png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // 12. POST /api/plan honors Wayback r<release_num>
    let plan_wb = http
        .post(format!("{base}/api/plan"))
        .header("X-GEHi-Token", &token)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "bbox": "10,10,80,60",
                "zoom": 2,
                "source": "wayback",
                "date": "r70001"
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(plan_wb.status().as_u16(), 200);
    let plan_wb_json: serde_json::Value =
        serde_json::from_slice(&plan_wb.bytes().await.unwrap()).unwrap();
    assert_eq!(plan_wb_json["plan"]["release_num"], 70001);

    // 13. POST /api/jobs/batch strictly rejects unknown source with 400
    let bad_batch = http
        .post(format!("{base}/api/jobs/batch"))
        .header("X-GEHi-Token", &token)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "tasks": [{
                    "id": "t1",
                    "bbox": "10,10,80,60",
                    "zoom": 2,
                    "source": "unknown_provider",
                    "out_path": tmp.path().join("bad.tif")
                }]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad_batch.status().as_u16(), 400);

    // 14. CORS allows loopback origin and blocks external web origins
    let cors_evil = http
        .get(format!("{base}/api/health"))
        .header("X-GEHi-Token", &token)
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(cors_evil.status().as_u16(), 200);
    assert!(
        cors_evil
            .headers()
            .get("access-control-allow-origin")
            .is_none(),
        "external Origin must not receive Access-Control-Allow-Origin"
    );

    let cors_local = http
        .get(format!("{base}/api/health"))
        .header("X-GEHi-Token", &token)
        .header("Origin", "http://127.0.0.1:8080")
        .send()
        .await
        .unwrap();
    assert_eq!(cors_local.status().as_u16(), 200);
    assert_eq!(
        cors_local
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://127.0.0.1:8080")
    );

    // 15. POST /api/config partial-update safety:
    // - conflicting no_proxy=true + non-empty proxies -> 400
    let cfg_conflict = http
        .post(format!("{base}/api/config"))
        .header("X-GEHi-Token", &token)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "no_proxy": true,
                "proxies": ["http://127.0.0.1:18080"]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_conflict.status().as_u16(), 400);

    // - updating only proxies while previously no_proxy=true must clear disable_system_proxy and apply proxies
    let cfg_apply = http
        .post(format!("{base}/api/config"))
        .header("X-GEHi-Token", &token)
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "proxies": ["http://127.0.0.1:18080"]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_apply.status().as_u16(), 200);
    let cfg_apply_json: serde_json::Value =
        serde_json::from_slice(&cfg_apply.bytes().await.unwrap()).unwrap();
    assert_eq!(cfg_apply_json["no_proxy"], false);
    assert_eq!(cfg_apply_json["egress_count"], 1);
    let metrics_after = http
        .get(format!("{base}/api/metrics"))
        .header("X-GEHi-Token", &token)
        .send()
        .await
        .unwrap();
    let metrics_after_json: serde_json::Value =
        serde_json::from_slice(&metrics_after.bytes().await.unwrap()).unwrap();
    assert_eq!(metrics_after_json["engine"]["egress"][0]["name"], "proxy-1");

    // 16. Export parity: COG/overviews preserves compression + returns CogReport + writes STAC 1.0.0 Item
    let restore_direct = http
        .post(format!("{base}/api/config"))
        .header("X-GEHi-Token", &token)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "no_proxy": true }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(restore_direct.status().as_u16(), 200);

    let out_cog_tif = tmp.path().join("export_zstd_cog.tif");
    let cog_job_resp = http
        .post(format!("{base}/api/jobs/download?token={token}"))
        .header("content-type", "application/json")
        .body(
            serde_json::json!({
                "bbox": "10,10,80,60",
                "zoom": 2,
                "date": "2024-09-01",
                "compression": "zstd",
                "overviews": true,
                "stac_json": true,
                "out_path": out_cog_tif,
                "overwrite": true
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cog_job_resp.status().as_u16(), 202);
    let cog_job_json: serde_json::Value =
        serde_json::from_slice(&cog_job_resp.bytes().await.unwrap()).unwrap();
    let cog_job_id = cog_job_json["job_id"].as_str().unwrap().to_owned();
    let mut cog_snap = serde_json::Value::Null;
    for _ in 0..60 {
        let snap_bytes = http
            .get(format!("{base}/api/jobs/{cog_job_id}?token={token}"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let snap: serde_json::Value = serde_json::from_slice(&snap_bytes).unwrap();
        if snap["job"]["status"] != "running" {
            cog_snap = snap;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        cog_snap["job"]["status"], "completed",
        "unexpected COG job snapshot: {cog_snap}"
    );
    assert_eq!(
        cog_snap["job"]["result"]["cog"]["backend"],
        "pure_rust_tiled_overviews"
    );
    let stac_path_str = cog_snap["job"]["result"]["stac_path"]
        .as_str()
        .expect("stac_path in job result");
    let stac_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(stac_path_str).unwrap()).unwrap();
    assert_eq!(stac_doc["stac_version"], "1.0.0");
    // Verify Zstd compression tag (50000) was preserved through overview building (not silently reset to Deflate=8).
    let tiff_reader = gehi_core::raster::TiffIfdReader::open(&out_cog_tif).unwrap();
    assert_eq!(tiff_reader.compression, 50000);

    // 17. Selective 32 MiB DefaultBodyLimit: /api/plan accepts >2 MiB inline GeoJSON while /api/viewport rejects >2 MiB with 413
    let padding = " ".repeat(2_200_000);
    let large_plan_body = format!(
        r#"{{"bbox":"10,10,80,60","zoom":2,"source":"google","date":"2024-09-01"{padding}}}"#
    );
    let large_plan_resp = http
        .post(format!("{base}/api/plan?token={token}"))
        .header("content-type", "application/json")
        .body(large_plan_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        large_plan_resp.status().as_u16(),
        200,
        "/api/plan must accept >2 MiB payloads under 32 MiB DefaultBodyLimit"
    );

    let large_vp_body = format!(r#"{{"center_lon":45.0,"center_lat":45.0,"zoom":2{padding}}}"#);
    let large_vp_resp = http
        .post(format!("{base}/api/viewport?token={token}"))
        .header("content-type", "application/json")
        .body(large_vp_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        large_vp_resp.status().as_u16(),
        413,
        "lightweight /api/viewport must retain default 2 MiB body limit"
    );

    // 18. GET /api/point-dates across zooms for both Google and Wayback (zero imagery HTTP)
    let pd_google_resp = http
        .get(format!(
            "{base}/api/point-dates?lon=45&lat=45&source=google&min_zoom=1&max_zoom=2&fallback=0&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(pd_google_resp.status().as_u16(), 200);
    let pd_google: serde_json::Value =
        serde_json::from_slice(&pd_google_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(pd_google["ok"], true);
    assert_eq!(pd_google["source"], "google");
    let per_zoom = pd_google["per_zoom"].as_array().unwrap();
    assert_eq!(per_zoom.len(), 2);
    let z2_row = per_zoom.iter().find(|r| r["zoom"] == 2).unwrap();
    assert_eq!(z2_row["date_count"], 1);
    assert_eq!(z2_row["is_fallback"], false);
    assert_eq!(z2_row["dated_tiles"][0]["date"], "2024-09-01");
    assert_eq!(z2_row["dated_tiles"][0]["copyright"], "Airbus DS");
    assert!(z2_row["gsd_m"].as_f64().unwrap() > 10_000.0);
    assert!(
        z2_row["tile_bounds"]["east"].as_f64().unwrap()
            > z2_row["tile_bounds"]["west"].as_f64().unwrap()
    );

    let pd_wb_resp = http
        .get(format!(
            "{base}/api/point-dates?lon=45&lat=45&source=wayback&min_zoom=2&max_zoom=2&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(pd_wb_resp.status().as_u16(), 200);
    let pd_wb: serde_json::Value =
        serde_json::from_slice(&pd_wb_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(pd_wb["ok"], true);
    assert_eq!(pd_wb["source"], "wayback");
    assert_eq!(pd_wb["per_zoom"][0]["zoom"], 2);
    assert_eq!(pd_wb["per_zoom"][0]["dated_tiles"][0]["release_num"], 70001);
    assert_eq!(pd_wb["per_zoom"][0]["dated_tiles"][0]["source"], "wayback");

    // 19. Aggregated dual-source (`source=all`) on /api/dates and /api/point-dates
    let dates_all_resp = http
        .get(format!(
            "{base}/api/dates?bbox=10,10,80,60&z=2&source=all&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(dates_all_resp.status().as_u16(), 200);
    let dates_all: serde_json::Value =
        serde_json::from_slice(&dates_all_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(dates_all["ok"], true);
    let tl_all = dates_all["timeline"].as_array().unwrap();
    assert!(tl_all.iter().any(|e| e["source"] == "google"));
    assert!(tl_all.iter().any(|e| e["source"] == "wayback"));

    let pd_all_resp = http
        .get(format!(
            "{base}/api/point-dates?lon=45&lat=45&source=all&min_zoom=2&max_zoom=2&token={token}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(pd_all_resp.status().as_u16(), 200);
    let pd_all: serde_json::Value =
        serde_json::from_slice(&pd_all_resp.bytes().await.unwrap()).unwrap();
    assert_eq!(pd_all["ok"], true);
    assert_eq!(pd_all["source"], "all");
    let z2_all_tiles = pd_all["per_zoom"][0]["dated_tiles"].as_array().unwrap();
    assert!(
        z2_all_tiles
            .iter()
            .any(|r| r["source"] == "google" && r["date"] == "2024-09-01")
    );
    assert!(
        z2_all_tiles
            .iter()
            .any(|r| r["source"] == "wayback" && r["release_num"] == 70001)
    );
    assert!(
        z2_all_tiles
            .iter()
            .all(|r| r["tile_id"].is_string() && r["tile_bounds"].is_object())
    );

    // Clean shutdown
    let _ = tx_stop.send(());
    srv_handle.await.unwrap();
    upstream_srv.abort();
    cfg_srv.abort();
}

#[tokio::test]
async fn priority_gate_orders_waiters_center_first_and_handles_cancellation() {
    let vp = ViewportTracker::new();
    // Before reporting a viewport, priority key is None (passthrough).
    assert!(vp.tile_priority_key(6, 40, 22).is_none());

    // Report viewport centered on tile (6, 40, 22) ~ (47.8 deg, 46.8 deg).
    let bounds_center = gehi_core::raster::xyz_tile_bounds(6, 40, 22).unwrap();
    vp.update(
        0.5 * (bounds_center.west + bounds_center.east),
        0.5 * (bounds_center.south + bounds_center.north),
        6,
        Some(10),
    );

    let p_center = vp.tile_priority_key(6, 40, 22).unwrap();
    let p_mid = vp.tile_priority_key(6, 42, 22).unwrap();
    let p_far = vp.tile_priority_key(6, 55, 22).unwrap();
    assert!(p_center < p_mid && p_mid < p_far);

    let gate = PriorityGate::new(1);
    let holder = gate.acquire(0).await;
    assert_eq!(gate.active(), 1);

    let order = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

    // Spawn waiters in reverse order (far -> cancelled -> mid -> center) while slot is occupied.
    let g_far = Arc::clone(&gate);
    let o_far = Arc::clone(&order);
    let t_far = tokio::spawn(async move {
        let _p = g_far.acquire(p_far).await;
        o_far.lock().unwrap().push("far");
    });

    let g_cancel = Arc::clone(&gate);
    let t_cancel = tokio::spawn(async move {
        let _p = g_cancel.acquire(p_center + 1).await;
    });

    let g_mid = Arc::clone(&gate);
    let o_mid = Arc::clone(&order);
    let t_mid = tokio::spawn(async move {
        let _p = g_mid.acquire(p_mid).await;
        o_mid.lock().unwrap().push("mid");
    });

    let g_center = Arc::clone(&gate);
    let o_center = Arc::clone(&order);
    let t_center = tokio::spawn(async move {
        let _p = g_center.acquire(p_center).await;
        o_center.lock().unwrap().push("center");
    });

    // Wait until all 4 tasks are queued in the min-heap.
    for _ in 0..40 {
        if gate.queued() == 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(gate.queued(), 4);

    // Abort one waiter before releasing holder to verify cancellation safety (zero permit leak).
    t_cancel.abort();
    let _ = t_cancel.await;

    // Release initial holder: waiters must admit strictly center -> mid -> far.
    drop(holder);
    t_center.await.unwrap();
    t_mid.await.unwrap();
    t_far.await.unwrap();

    assert_eq!(*order.lock().unwrap(), vec!["center", "mid", "far"]);
    assert_eq!(gate.active(), 0);
    assert_eq!(gate.queued(), 0);
}
