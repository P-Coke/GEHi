use flate2::Compression as FlateCompression;
use flate2::write::ZlibEncoder;
use gehi_core::{
    Aoi, AvailabilityOptions, BBox, BatchDownloadTask, BatchGpkgGroup, BatchGpkgLayerSpec,
    BatchOptions, CacheConfig, CacheManager, CacheMode, CatalogOptions, DEFAULT_MAX_RASTER_BYTES,
    DateMatchPolicy, DownloadOptions, EgressPoolConfig, EngineConfig, ErrorCode,
    FeatureSelectionRule, FeatureSpec, GehiEngine, GeoTiffWriterOptions, ImagerySource, JobLedger,
    KeyholeTile, Keystream, PackedDate, RasterGridSpec, ResolveOptions, RgbTile, SelectionRule,
    StreamingGeoTiffWriter, TILE_SIZE, TaskLedgerStatus, WindowPick, compile_from_catalog_csv,
    compile_selection, inspect_geotiff_metadata,
};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tiff_core::{ByteOrder, Compression as TiffCompression, Predictor};
use tiff_writer::JpegOptions;
use tiff_writer::compress::{BlockEncodingOptions, compress_block};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Minimal Mock Keyhole Fixture Builders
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

fn encrypt_with_keystream(ks: &Keystream, plain: &[u8]) -> Vec<u8> {
    let mut buf = plain.to_vec();
    ks.decrypt_in_place(&mut buf);
    buf
}

fn build_mock_dbroot(key: &[u8], quadtree_version: u32, providers: &[(u32, &str)]) -> Vec<u8> {
    let ks = Keystream::from_key(key).expect("valid mock key");
    let mut version_proto = Vec::new();
    push_varint_field(1, u64::from(quadtree_version), &mut version_proto);

    let mut root_proto = Vec::new();
    push_bytes_field(13, &version_proto, &mut root_proto);

    for &(id, copyright) in providers {
        let mut copy_proto = Vec::new();
        push_bytes_field(2, copyright.as_bytes(), &mut copy_proto);
        let mut prov_proto = Vec::new();
        push_varint_field(1, u64::from(id), &mut prov_proto);
        push_bytes_field(2, &copy_proto, &mut prov_proto);
        push_bytes_field(3, &prov_proto, &mut root_proto);
    }

    let packed = pack_zlib(&root_proto);
    let encrypted = encrypt_with_keystream(&ks, &packed);

    let mut enc_dbroot = Vec::new();
    push_bytes_field(2, key, &mut enc_dbroot);
    push_bytes_field(3, &encrypted, &mut enc_dbroot);
    enc_dbroot
}

struct MockDatedEntry {
    date: PackedDate,
    epoch: u32,
    provider: u32,
}

struct MockNodeSpec {
    path: String,
    cache_node_epoch: u32,
    dated: Vec<MockDatedEntry>,
}

fn build_mock_packet(ks: &Keystream, packet_epoch: u32, nodes: &[MockNodeSpec]) -> Vec<u8> {
    let mut pkt = Vec::new();
    push_varint_field(1, u64::from(packet_epoch), &mut pkt);

    for node in nodes {
        let subindex = KeyholeTile::subindex(&node.path).expect("valid mock node path");
        let mut node_proto = Vec::new();
        push_varint_field(1, 0x0f, &mut node_proto);
        push_varint_field(2, u64::from(node.cache_node_epoch), &mut node_proto);

        if !node.dated.is_empty() {
            let mut layer_proto = Vec::new();
            push_varint_field(1, 3, &mut layer_proto); // IMAGERY_HISTORY
            push_varint_field(2, u64::from(packet_epoch), &mut layer_proto);

            let mut hist_proto = Vec::new();
            for entry in &node.dated {
                let mut tile_proto = Vec::new();
                push_varint_field(1, u64::from(entry.date.0), &mut tile_proto);
                push_varint_field(2, u64::from(entry.epoch), &mut tile_proto);
                push_varint_field(3, u64::from(entry.provider), &mut tile_proto);
                push_bytes_field(1, &tile_proto, &mut hist_proto);
            }
            push_bytes_field(4, &hist_proto, &mut layer_proto);
            push_bytes_field(3, &layer_proto, &mut node_proto);
        }

        let mut sparse = Vec::new();
        push_varint_field(3, u64::from(subindex), &mut sparse);
        push_bytes_field(4, &node_proto, &mut sparse);
        push_group_field(2, &sparse, &mut pkt);
    }

    let packed = pack_zlib(&pkt);
    encrypt_with_keystream(ks, &packed)
}

fn make_solid_jpeg(rgb: [u8; 3]) -> Vec<u8> {
    let mut raw = vec![0u8; TILE_SIZE * TILE_SIZE * 3];
    for px in raw.as_chunks_mut::<3>().0 {
        *px = rgb;
    }
    let jpeg_opts = JpegOptions { quality: 92 };
    compress_block(
        &raw,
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
    .expect("synthetic JPEG encode")
}

struct MockServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

async fn start_mock_server(routes: HashMap<String, Vec<u8>>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let routes = Arc::new(routes);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let routes = Arc::clone(&routes);
            let hits = Arc::clone(&hits_c);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                hits.fetch_add(1, Ordering::Relaxed);

                if let Some(body) = routes.get(path) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else {
                    let header =
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(header.as_bytes()).await;
                }
            });
        }
    });

    MockServer {
        base_url: format!("http://{addr}"),
        hits,
        _handle: handle,
    }
}

fn test_engine(base_url: &str, cache_dir: &std::path::Path, mode: CacheMode) -> GehiEngine {
    let cfg = EngineConfig {
        cache: CacheConfig {
            dir: cache_dir.to_path_buf(),
            mode,
            ..CacheConfig::default()
        },
        allow_custom_hosts: true,
        base_url_override: Some(base_url.to_owned()),
        disable_system_proxy: true,
        ..EngineConfig::default()
    };
    GehiEngine::new(cfg).expect("engine init")
}

// ---------------------------------------------------------------------------
// 1. Unified Core Defaults & Multi-Proxy Config Loader Tests
// ---------------------------------------------------------------------------

#[test]
fn unified_core_defaults_match_v02_spec() {
    let cache_cfg = CacheConfig::default();
    assert_eq!(cache_cfg.mode, CacheMode::MetaOnly);
    assert_eq!(cache_cfg.l1_packet_mb, 128);
    assert_eq!(cache_cfg.l1_tile_mb, 64);

    let dl_opts = DownloadOptions::default();
    assert!(!dl_opts.alpha);
    assert!(!dl_opts.clip_to_aoi);
    assert_eq!(dl_opts.fallback_levels, 0);
    assert!(!dl_opts.overwrite);

    let eng_cfg = EngineConfig::default();
    assert!(!eng_cfg.disable_system_proxy);
    assert_eq!(eng_cfg.max_raster_bytes, DEFAULT_MAX_RASTER_BYTES);
    assert_eq!(eng_cfg.max_raster_bytes, 512 * 1024 * 1024);
}

#[test]
fn egress_pool_config_loads_plaintext_json_and_toml() {
    // Plaintext with comments and `direct`
    let txt = r#"
        # comment line
        direct
        http://127.0.0.1:7890 # inline comment
        socks5://user:pass@127.0.0.1:1080
    "#;
    let pool_txt = EgressPoolConfig::from_proxy_str(txt, Some("txt")).unwrap();
    assert!(pool_txt.include_direct);
    assert_eq!(pool_txt.egresses.len(), 2);
    let resolved = pool_txt.into_egresses();
    assert_eq!(resolved.len(), 3);
    assert!(resolved[0].proxy_url.is_none());
    assert_eq!(
        resolved[1].proxy_url.as_deref(),
        Some("http://127.0.0.1:7890")
    );

    // JSON structured config
    let json = r#"{
        "include_direct": true,
        "egresses": [
            {
                "name": "jp-node",
                "proxy_url": "http://10.0.0.1:8080",
                "connections": 6,
                "min_concurrency": 8,
                "initial_concurrency": 32,
                "max_concurrency": 256,
                "max_rps": 120.0
            }
        ]
    }"#;
    let pool_json = EgressPoolConfig::from_proxy_str(json, Some("json")).unwrap();
    let egresses = pool_json.into_egresses();
    assert_eq!(egresses.len(), 2);
    assert_eq!(egresses[1].name, "jp-node");
    assert_eq!(egresses[1].connections, 6);
    assert_eq!(egresses[1].max_concurrency, 256);
    assert_eq!(egresses[1].max_rps, Some(120.0));

    // TOML structured config
    let toml_doc = r#"
        include_direct = false

        [[egresses]]
        name = "sg-node"
        proxy_url = "socks5://10.0.0.2:1080"
        connections = 4
        max_concurrency = 128
    "#;
    let tmp = TempDir::new().unwrap();
    let toml_path = tmp.path().join("proxies.toml");
    std::fs::write(&toml_path, toml_doc).unwrap();
    let pool_toml = EgressPoolConfig::from_proxy_file(&toml_path).unwrap();
    let toml_egresses = pool_toml.into_egresses();
    assert_eq!(toml_egresses.len(), 1);
    assert_eq!(toml_egresses[0].name, "sg-node");
    assert_eq!(toml_egresses[0].connections, 4);
}

// ---------------------------------------------------------------------------
// 2. SQLite WAL Hardening: has_tile, LRU touch, Automatic Background Pruning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cache_has_tile_and_automatic_background_pruning() {
    let tmp = TempDir::new().unwrap();
    let max_bytes = 200 * 1024; // 200 KiB tight limit to trigger auto-pruning
    let cache = CacheManager::new(CacheConfig {
        dir: tmp.path().to_path_buf(),
        mode: CacheMode::Full,
        l1_packet_mb: 8,
        l1_tile_mb: 1,
        max_tile_cache_bytes: max_bytes,
        dbroot_ttl_secs: 3600,
    })
    .unwrap();

    assert!(!cache.has_tile("0123", 1, 0x100, false).await.unwrap());

    // Insert 70 tiles × 10 KiB = 700 KiB (> 200 KiB limit and >= 64 writes to trigger auto-prune).
    let payload = vec![0xABu8; 10 * 1024];
    for i in 0..70u32 {
        let p = format!("0123{:02}", i % 4);
        cache
            .put_tile(&p, i + 1, 0x1000 + i, false, payload.clone())
            .await
            .unwrap();
    }
    cache.flush().await.unwrap();

    // Check fast has_tile on the most recently inserted tile.
    assert!(
        cache
            .has_tile("012301", 70, 0x1000 + 69, false)
            .await
            .unwrap()
    );

    let stats = cache.stats().await.unwrap();
    let l3 = stats.l3_tiles.expect("L3 tiles enabled in Full mode");
    assert!(
        l3.total_bytes <= max_bytes,
        "expected L3 auto-prune to keep total_bytes ({}) <= max_bytes ({max_bytes})",
        l3.total_bytes
    );
    assert_eq!(stats.total_sqlite_lock_errors, 0);
}

// ---------------------------------------------------------------------------
// 3. Honest GeoTIFF Metadata Inspection (Pure-Rust TIFF IFD & gdalinfo)
// ---------------------------------------------------------------------------

#[test]
fn inspect_geotiff_metadata_reads_exact_dimensions_and_geotransform() {
    let tmp = TempDir::new().unwrap();
    let tif_path = tmp.path().join("meta_check.tif");
    let bbox = BBox::new(116.0, 39.0, 116.5, 39.5).unwrap();
    let grid = RasterGridSpec::from_bbox(&bbox, 8).unwrap();

    let mut writer =
        StreamingGeoTiffWriter::create(&tif_path, grid, GeoTiffWriterOptions::default()).unwrap();
    let empty: Vec<(KeyholeTile, &RgbTile)> = Vec::new();
    for s in 0..grid.tiles_down() {
        writer.write_stripe_from_tiles(s, &empty, None).unwrap();
    }
    let write_report = writer.finish_with_overwrite(false).unwrap();

    let meta = inspect_geotiff_metadata(&tif_path, None).unwrap();
    assert_eq!(meta.width, write_report.width);
    assert_eq!(meta.height, write_report.height);
    for i in 0..6 {
        assert!(
            (meta.geotransform[i] - write_report.geotransform[i]).abs() < 1e-12,
            "gt[{i}] mismatch: {} vs {}",
            meta.geotransform[i],
            write_report.geotransform[i]
        );
    }
}

// ---------------------------------------------------------------------------
// 4. OOM Protection, Overwrite Safety, Catalog/Selection & Flattened Batch + Resume
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v02_catalog_selection_flattened_batch_overwrite_and_resume() {
    let key: Vec<u8> = (0..1024).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let ks = Keystream::from_key(&key).unwrap();
    let qv = 900u32;

    let d1 = PackedDate::from_ymd(2022, 6, 15).unwrap();
    let d2 = PackedDate::from_ymd(2023, 7, 20).unwrap();

    // Two adjacent/overlapping zoom-3 tiles in the root packet (level 3 fits in root packet "0").
    let t1 = KeyholeTile::from_path("0123").unwrap();
    let t2 = KeyholeTile::from_path("0122").unwrap();

    let root_pkt = build_mock_packet(
        &ks,
        qv,
        &[
            MockNodeSpec {
                path: t1.path.clone(),
                cache_node_epoch: qv,
                dated: vec![
                    MockDatedEntry {
                        date: d1,
                        epoch: 10,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d2,
                        epoch: 11,
                        provider: 2,
                    },
                ],
            },
            MockNodeSpec {
                path: t2.path.clone(),
                cache_node_epoch: qv,
                dated: vec![
                    MockDatedEntry {
                        date: d1,
                        epoch: 10,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d2,
                        epoch: 11,
                        provider: 2,
                    },
                ],
            },
        ],
    );

    let dbroot = build_mock_dbroot(&key, qv, &[(1, "Maxar Technologies"), (2, "Airbus DS")]);
    let jpeg_1 = encrypt_with_keystream(&ks, &make_solid_jpeg([20, 140, 220]));
    let jpeg_2 = encrypt_with_keystream(&ks, &make_solid_jpeg([220, 90, 40]));

    let mut routes = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".to_owned(),
        dbroot,
    );
    routes.insert(format!("/flatfile?db=tm&qp-0-q.{qv}"), root_pkt);
    for t in [&t1, &t2] {
        routes.insert(
            format!("/flatfile?db=tm&f1-{}-i.10-{}", t.path, d1.to_hex()),
            jpeg_1.clone(),
        );
        routes.insert(
            format!("/flatfile?db=tm&f1-{}-i.11-{}", t.path, d2.to_hex()),
            jpeg_2.clone(),
        );
    }

    let server = start_mock_server(routes).await;
    let tmp = TempDir::new().unwrap();
    let engine = test_engine(
        &server.base_url,
        &tmp.path().join("cache"),
        CacheMode::MetaOnly,
    );

    // Build 2 overlapping features sharing tile t1 (inset slightly so bbox doesn't touch adjacent tiles).
    let b1 = t1.bounds();
    let b2 = t2.bounds();
    let inset = |b: BBox| {
        let dx = (b.east - b.west) * 0.1;
        let dy = (b.north - b.south) * 0.1;
        BBox::new(b.west + dx, b.south + dy, b.east - dx, b.north - dy).unwrap()
    };
    let f1 = FeatureSpec::new("site_a", Aoi::from_bbox(inset(b1)));
    let f2 = FeatureSpec::new(
        "site_b",
        Aoi::from_bbox(inset(
            BBox::new(
                b1.west.min(b2.west),
                b1.south.min(b2.south),
                b1.east.max(b2.east),
                b1.north.max(b2.north),
            )
            .unwrap(),
        )),
    );
    let features = vec![f1.clone(), f2.clone()];

    // A. OOM protection in fetch_raster_buffer
    let oom_err = engine
        .fetch_raster_buffer(
            &f1.aoi,
            3,
            &DownloadOptions {
                max_raster_bytes: Some(128), // tiny cap -> must reject with BudgetExceeded
                ..DownloadOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(oom_err.code, ErrorCode::BudgetExceeded);

    // B. query_availability guardrail
    let avail_err = engine
        .query_availability_with_limit(&f2.aoi, 3, &AvailabilityOptions::default(), Some(1), false)
        .await
        .unwrap_err();
    assert_eq!(avail_err.code, ErrorCode::BudgetExceeded);

    // C. query_catalog: ONE joint BFS pass + provider filter + CSV/Matrix export
    let catalog = engine
        .query_catalog(
            &features,
            &CatalogOptions {
                zoom: 3,
                date_from: None,
                date_to: None,
                min_coverage: 0.5,
                provider_include: Some(vec!["Maxar".to_owned(), "Airbus".to_owned()]),
                provider_exclude: None,
                source: ImagerySource::GoogleEarth,
                fallback_levels: 0,
                max_tiles: Some(100),
                force_no_limit: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(catalog.feature_count, 2);
    assert_eq!(
        catalog.qp_requests_http, 1,
        "ONE joint BFS packet request across all features"
    );
    assert_eq!(catalog.entries.len(), 4); // 2 features × 2 dates

    let catalog_csv = tmp.path().join("catalog.csv");
    let matrix_csv = tmp.path().join("matrix.csv");
    catalog.write_catalog_csv(&catalog_csv).unwrap();
    catalog.write_coverage_matrix_csv(&matrix_csv).unwrap();
    assert!(catalog_csv.is_file());
    assert!(matrix_csv.is_file());

    // Edit catalog.csv to mark `site_a` 2022-06-15 as `select=1` and test `compile_from_catalog_csv`.
    let csv_text = std::fs::read_to_string(&catalog_csv).unwrap();
    let edited = csv_text.replacen(
        "site_a,google_earth,2022-06-15,2022,06,1,Maxar Technologies,1.0000,1,1,3,0",
        "site_a,google_earth,2022-06-15,2022,06,1,Maxar Technologies,1.0000,1,1,3,1",
        1,
    );
    std::fs::write(&catalog_csv, edited).unwrap();
    let csv_tasks = compile_from_catalog_csv(
        &catalog_csv,
        &features,
        tmp.path().join("csv_out"),
        &DownloadOptions::default(),
    )
    .unwrap();
    assert_eq!(csv_tasks.len(), 1);
    assert_eq!(csv_tasks[0].id, "site_a@2022-06-15");

    // D. Declarative Selection Compiler (Yearly + seasonal window)
    let rules = vec![FeatureSelectionRule::global(SelectionRule::Yearly {
        from_year: 2022,
        to_year: 2023,
        season_from: Some((5, 1)),
        season_to: Some((8, 31)),
        pick: WindowPick::BestCoverage,
        min_coverage: 0.9,
    })];
    let batch_out = tmp.path().join("batch_out");
    let tasks = compile_selection(
        &catalog,
        &features,
        &rules,
        &batch_out,
        &DownloadOptions {
            match_policy: DateMatchPolicy::Exact,
            write_provenance: true,
            world_file: true,
            ..DownloadOptions::default()
        },
    )
    .unwrap();
    assert_eq!(tasks.len(), 4); // 2 features × 2 years

    // E. Batch duplicate output check
    let dup_err = engine
        .download_batch(vec![tasks[0].clone(), tasks[0].clone()], None, None)
        .await
        .unwrap_err();
    assert_eq!(dup_err.code, ErrorCode::InvalidInput);

    // F. Global Flattened Batch Scheduler + JobLedger
    let job_dir = tmp.path().join("job_ledger");
    let batch_res = engine
        .download_batch_with_options(
            tasks.clone(),
            &BatchOptions {
                max_active_tasks: 16,
                job_dir: Some(job_dir.clone()),
                ..BatchOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(batch_res.len(), 4);
    for r in &batch_res {
        assert!(r.error.is_none(), "task {} failed: {:?}", r.id, r.error);
        assert!(r.out_path.is_file());
    }

    // 4 tasks share tiles (t1, t2) × (d1, d2) -> strictly 4 unique tile HTTP fetches!
    let metrics = engine.metrics();
    assert_eq!(
        metrics.tile_requests_http, 4,
        "shared URLs across overlapping features must be fetched strictly ONCE"
    );

    // Verify JobLedger persisted job_state.jsonl, failed_tasks.jsonl, failed_tasks.csv
    assert!(job_dir.join("job_state.jsonl").is_file());
    assert!(job_dir.join("failed_tasks.jsonl").is_file());
    assert!(job_dir.join("failed_tasks.csv").is_file());
    let ledger = JobLedger::open(&job_dir).unwrap();
    assert_eq!(ledger.entries().len(), 4);
    assert!(
        ledger
            .entries()
            .values()
            .all(|e| e.status == TaskLedgerStatus::Done)
    );

    // G. Overwrite safety: re-downloading an existing file with overwrite=false MUST fail!
    let ow_err = engine
        .download_geotiff(
            &tasks[0].aoi,
            tasks[0].zoom,
            &tasks[0].out_path,
            &DownloadOptions {
                target_date: Some(d1),
                overwrite: false,
                ..DownloadOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(ow_err.code, ErrorCode::InvalidInput);

    // H. One-Click Resume: all 4 tasks are already Done with non-empty outputs -> 0 new HTTP hits!
    let hits_before_resume = server.hits.load(Ordering::Relaxed);
    let resumed = engine
        .resume_batch(&job_dir, tasks, true, None, None)
        .await
        .unwrap();
    assert_eq!(resumed.len(), 4);
    assert_eq!(
        server.hits.load(Ordering::Relaxed),
        hits_before_resume,
        "resume_batch must skip already-done tasks with 0 HTTP requests"
    );

    // I. Flattened Concurrent `download_batch_gpkg` + JobLedger + 0-HTTP-request resume!
    let gpkg_dir = tmp.path().join("gpkg_out");
    let gpkg_job_dir = tmp.path().join("gpkg_job_ledger");
    let gpkg_groups = vec![
        BatchGpkgGroup {
            id: "site_a".to_owned(),
            out_path: gpkg_dir.join("site_a.gpkg"),
            overwrite: false,
            layers: vec![
                BatchGpkgLayerSpec {
                    layer_name: "ge_2022_06_15_z3".to_owned(),
                    aoi: f1.aoi.clone(),
                    zoom: 3,
                    resolve_opts: ResolveOptions {
                        target_date: Some(d1),
                        match_policy: DateMatchPolicy::Exact,
                        ..ResolveOptions::default()
                    },
                    force_no_limit: false,
                },
                BatchGpkgLayerSpec {
                    layer_name: "ge_2023_07_20_z3".to_owned(),
                    aoi: f1.aoi.clone(),
                    zoom: 3,
                    resolve_opts: ResolveOptions {
                        target_date: Some(d2),
                        match_policy: DateMatchPolicy::Exact,
                        ..ResolveOptions::default()
                    },
                    force_no_limit: false,
                },
            ],
        },
        BatchGpkgGroup {
            id: "site_b".to_owned(),
            out_path: gpkg_dir.join("site_b.gpkg"),
            overwrite: false,
            layers: vec![
                BatchGpkgLayerSpec {
                    layer_name: "ge_2022_06_15_z3".to_owned(),
                    aoi: f2.aoi.clone(),
                    zoom: 3,
                    resolve_opts: ResolveOptions {
                        target_date: Some(d1),
                        match_policy: DateMatchPolicy::Exact,
                        ..ResolveOptions::default()
                    },
                    force_no_limit: false,
                },
                BatchGpkgLayerSpec {
                    layer_name: "ge_2023_07_20_z3".to_owned(),
                    aoi: f2.aoi.clone(),
                    zoom: 3,
                    resolve_opts: ResolveOptions {
                        target_date: Some(d2),
                        match_policy: DateMatchPolicy::Exact,
                        ..ResolveOptions::default()
                    },
                    force_no_limit: false,
                },
            ],
        },
    ];

    let gpkg_res = engine
        .download_batch_gpkg(
            gpkg_groups.clone(),
            &BatchOptions {
                max_active_tasks: 16,
                job_dir: Some(gpkg_job_dir.clone()),
                ..BatchOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(gpkg_res.len(), 2);
    for r in &gpkg_res {
        assert!(
            r.error.is_none(),
            "gpkg group {} failed: {:?}",
            r.id,
            r.error
        );
        assert!(r.out_path.is_file());
        let rep = r.report.as_ref().expect("gpkg write report");
        assert_eq!(rep.layers.len(), 2);
        assert!(rep.total_tiles >= 2);
    }
    assert!(gpkg_job_dir.join("job_state.jsonl").is_file());
    assert!(gpkg_job_dir.join("failed_tasks.jsonl").is_file());
    assert!(gpkg_job_dir.join("failed_tasks.csv").is_file());
    let gpkg_ledger = JobLedger::open(&gpkg_job_dir).unwrap();
    assert_eq!(gpkg_ledger.entries().len(), 2);
    assert!(
        gpkg_ledger
            .entries()
            .values()
            .all(|e| e.status == TaskLedgerStatus::Done)
    );

    // Resume GPKG batch -> strictly 0 HTTP requests!
    let hits_before_gpkg_resume = server.hits.load(Ordering::Relaxed);
    let gpkg_resumed = engine
        .download_batch_gpkg(
            gpkg_groups,
            &BatchOptions {
                max_active_tasks: 16,
                job_dir: Some(gpkg_job_dir),
                retry_only_retryable: true,
                ..BatchOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(gpkg_resumed.len(), 2);
    assert!(gpkg_resumed.iter().all(|r| r.error.is_none()));
    assert_eq!(
        server.hits.load(Ordering::Relaxed),
        hits_before_gpkg_resume,
        "download_batch_gpkg resume must skip already-done groups with 0 HTTP requests"
    );
}

#[tokio::test]
async fn batch_geotiff_continuous_sliding_window_max_overlap_dedups_and_completes() {
    let key: Vec<u8> = (0..1024).map(|i| ((i * 19 + 11) % 251) as u8).collect();
    let ks = Keystream::from_key(&key).unwrap();
    let qv = 910u32;

    let d1 = PackedDate::from_ymd(2021, 5, 10).unwrap();
    let d2 = PackedDate::from_ymd(2024, 8, 22).unwrap();

    // Four children of "012" at zoom 3 (all fit in root packet "0"):
    // 0120 (SW), 0121 (SE) form the southern pair; 0122 (NE), 0123 (NW) form the northern pair.
    let tiles = [
        KeyholeTile::from_path("0120").unwrap(),
        KeyholeTile::from_path("0121").unwrap(),
        KeyholeTile::from_path("0122").unwrap(),
        KeyholeTile::from_path("0123").unwrap(),
    ];

    let nodes: Vec<MockNodeSpec> = tiles
        .iter()
        .map(|t| MockNodeSpec {
            path: t.path.clone(),
            cache_node_epoch: qv,
            dated: vec![
                MockDatedEntry {
                    date: d1,
                    epoch: 20,
                    provider: 1,
                },
                MockDatedEntry {
                    date: d2,
                    epoch: 21,
                    provider: 2,
                },
            ],
        })
        .collect();

    let root_pkt = build_mock_packet(&ks, qv, &nodes);
    let dbroot = build_mock_dbroot(&key, qv, &[(1, "Maxar Technologies"), (2, "Airbus DS")]);
    let jpeg_1 = encrypt_with_keystream(&ks, &make_solid_jpeg([40, 180, 90]));
    let jpeg_2 = encrypt_with_keystream(&ks, &make_solid_jpeg([190, 70, 150]));

    let mut routes = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".to_owned(),
        dbroot,
    );
    routes.insert(format!("/flatfile?db=tm&qp-0-q.{qv}"), root_pkt);
    for t in &tiles {
        routes.insert(
            format!("/flatfile?db=tm&f1-{}-i.20-{}", t.path, d1.to_hex()),
            jpeg_1.clone(),
        );
        routes.insert(
            format!("/flatfile?db=tm&f1-{}-i.21-{}", t.path, d2.to_hex()),
            jpeg_2.clone(),
        );
    }

    let server = start_mock_server(routes).await;
    let tmp = TempDir::new().unwrap();
    // MetaOnly mode disables L3 tile cache so deduplication is strictly proven by
    // the continuous sliding window + max-overlap greedy admission scheduler.
    let engine = test_engine(
        &server.base_url,
        &tmp.path().join("cache"),
        CacheMode::MetaOnly,
    );

    let union_inset = |subset: &[&KeyholeTile]| -> Aoi {
        let mut west = f64::INFINITY;
        let mut south = f64::INFINITY;
        let mut east = f64::NEG_INFINITY;
        let mut north = f64::NEG_INFINITY;
        for t in subset {
            let b = t.bounds();
            west = west.min(b.west);
            south = south.min(b.south);
            east = east.max(b.east);
            north = north.max(b.north);
        }
        let dx = (east - west) * 0.1;
        let dy = (north - south) * 0.1;
        Aoi::from_bbox(BBox::new(west + dx, south + dy, east - dx, north - dy).unwrap())
    };

    let aoi_south = union_inset(&[&tiles[0], &tiles[1]]); // {0120, 0121}
    let aoi_north = union_inset(&[&tiles[2], &tiles[3]]); // {0122, 0123}
    let aoi_all = union_inset(&[&tiles[0], &tiles[1], &tiles[2], &tiles[3]]); // all 4

    let out_dir = tmp.path().join("sliding_out");
    let make_task = |id: &str, aoi: Aoi, date: PackedDate| BatchDownloadTask {
        id: id.to_owned(),
        aoi,
        zoom: 3,
        out_path: out_dir.join(format!("{id}.tif")),
        source: gehi_core::ImagerySource::GoogleEarth,
        options: DownloadOptions {
            target_date: Some(date),
            match_policy: DateMatchPolicy::Exact,
            write_provenance: true,
            ..DownloadOptions::default()
        },
    };

    // Interleave 2 disjoint date clusters across 6 tasks with max_active_tasks = 2:
    // Fixed waves would pair (t0, t1), (t2, t3), (t4, t5) and fetch 16 tiles.
    // Max-overlap greedy sliding window admits overlapping partners (t0->t2->t4, then t1->t3->t5)
    // and fetches strictly 8 unique tiles (4 tiles × 2 dates)!
    let tasks = vec![
        make_task("t0_d1_south", aoi_south.clone(), d1),
        make_task("t1_d2_south", aoi_south, d2),
        make_task("t2_d1_all", aoi_all.clone(), d1),
        make_task("t3_d2_all", aoi_all, d2),
        make_task("t4_d1_north", aoi_north.clone(), d1),
        make_task("t5_d2_north", aoi_north, d2),
    ];
    let expected_ids: Vec<String> = tasks.iter().map(|t| t.id.clone()).collect();

    let job_dir = tmp.path().join("sliding_job_ledger");
    let results = engine
        .download_batch_with_options(
            tasks,
            &BatchOptions {
                max_active_tasks: 2,
                job_dir: Some(job_dir.clone()),
                ..BatchOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

    // 1. All 6 tasks succeed and preserve original task ordering.
    assert_eq!(results.len(), 6);
    let actual_ids: Vec<String> = results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(actual_ids, expected_ids);
    for r in &results {
        assert!(r.error.is_none(), "task {} failed: {:?}", r.id, r.error);
        assert!(
            r.out_path.is_file(),
            "missing output {}",
            r.out_path.display()
        );
        let rep = r.report.as_ref().expect("download report present");
        assert!(rep.bytes_written > 0);
        assert!(rep.provenance_path.as_ref().is_some_and(|p| p.is_file()));
    }

    // 2. Shared tiles across overlapping tasks are fetched strictly ONCE (4 tiles × 2 dates = 8).
    let metrics = engine.metrics();
    assert_eq!(
        metrics.tile_requests_http, 8,
        "max-overlap greedy sliding window must deduplicate shared tiles to strictly 8 HTTP fetches"
    );

    // 3. JobLedger records all 6 tasks cleanly as Done.
    let ledger = JobLedger::open(&job_dir).unwrap();
    assert_eq!(ledger.entries().len(), 6);
    for id in &expected_ids {
        let entry = ledger.get(id).expect("ledger entry exists");
        assert_eq!(entry.status, TaskLedgerStatus::Done);
        assert!(entry.provenance.is_some());
    }
}

#[tokio::test]
async fn test_effective_compression_and_snapping_reported_explicitly() {
    let key: Vec<u8> = (0..1024).map(|i| ((i * 19 + 11) % 251) as u8).collect();
    let ks = Keystream::from_key(&key).unwrap();
    let qv = 880u32;
    let d1 = PackedDate::from_ymd(2024, 6, 15).unwrap();
    let tile = KeyholeTile::from_path("0120").unwrap();
    let nodes = vec![MockNodeSpec {
        path: tile.path.clone(),
        cache_node_epoch: qv,
        dated: vec![MockDatedEntry {
            date: d1,
            epoch: 20,
            provider: 1,
        }],
    }];
    let root_pkt = build_mock_packet(&ks, qv, &nodes);
    let dbroot = build_mock_dbroot(&key, qv, &[(1, "Maxar Technologies")]);
    let jpeg_1 = encrypt_with_keystream(&ks, &make_solid_jpeg([40, 180, 90]));

    let mut routes = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".to_owned(),
        dbroot,
    );
    routes.insert(format!("/flatfile?db=tm&qp-0-q.{qv}"), root_pkt);
    routes.insert(
        format!("/flatfile?db=tm&f1-{}-i.20-{}", tile.path, d1.to_hex()),
        jpeg_1,
    );

    let server = start_mock_server(routes).await;
    let tmp = TempDir::new().unwrap();
    let cache_dir = tmp.path().join("cache");
    let engine = test_engine(&server.base_url, &cache_dir, CacheMode::Full);

    let b = tile.bounds();
    let dx = (b.east - b.west) * 0.1;
    let dy = (b.north - b.south) * 0.1;
    let aoi =
        Aoi::from_bbox(BBox::new(b.west + dx, b.south + dy, b.east - dx, b.north - dy).unwrap());

    // 1. Default options -> jpeg_passthrough active and grid_snapped_to_tiles = true.
    let pt_path = tmp.path().join("passthrough.tif");
    let pt_rep = engine
        .download_geotiff(
            &aoi,
            3,
            &pt_path,
            &DownloadOptions {
                target_date: Some(d1),
                match_policy: DateMatchPolicy::Exact,
                write_provenance: true,
                overwrite: true,
                ..DownloadOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(pt_rep.effective_compression, "jpeg_passthrough");
    assert!(pt_rep.grid_snapped_to_tiles);
    assert_eq!(pt_rep.provenance.effective_compression, "jpeg_passthrough");
    assert!(pt_rep.provenance.grid_snapped_to_tiles);

    // 2. Enabling alpha forces automatic fallback from jpeg_passthrough -> deflate & grid_snapped_to_tiles = false.
    let alpha_path = tmp.path().join("alpha_fallback.tif");
    let alpha_rep = engine
        .download_geotiff(
            &aoi,
            3,
            &alpha_path,
            &DownloadOptions {
                target_date: Some(d1),
                match_policy: DateMatchPolicy::Exact,
                alpha: true,
                write_provenance: true,
                overwrite: true,
                ..DownloadOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(alpha_rep.effective_compression, "deflate");
    assert!(!alpha_rep.grid_snapped_to_tiles);
    assert_eq!(alpha_rep.provenance.effective_compression, "deflate");
    assert!(!alpha_rep.provenance.grid_snapped_to_tiles);
}

#[test]
fn test_latest_n_and_dual_source_fallback_selection() {
    use gehi_core::{
        CatalogEntry, CatalogFeatureSummary, CatalogReport, FeatureSelectionRule, ImagerySource,
        SelectionRule, WindowPick, compile_selection, compile_selection_with_preferred_source,
    };

    let tmp = TempDir::new().unwrap();
    let f1 = FeatureSpec::new("f1", Aoi::from_bbox(BBox::new(0.0, 0.0, 1.0, 1.0).unwrap()));
    let f2 = FeatureSpec::new("f2", Aoi::from_bbox(BBox::new(2.0, 0.0, 3.0, 1.0).unwrap()));
    let features = vec![f1, f2];

    let make_entry = |fid: &str, src: ImagerySource, iso: &str, cov: f64| {
        let pd = PackedDate::parse_iso(iso).unwrap();
        CatalogEntry {
            feature_id: fid.to_owned(),
            source: src,
            date: iso.to_owned(),
            packed_date: pd,
            year: pd.year() as u16,
            month: pd.month() as u8,
            provider_id: 1,
            provider_name: "Test".to_owned(),
            coverage_ratio: cov,
            exact_tiles: 10,
            total_tiles: 10,
            zoom: 16,
            select: false,
        }
    };

    let mut google_cat = CatalogReport {
        source: ImagerySource::GoogleEarth,
        zoom: 16,
        feature_count: 2,
        total_tiles_unique: 20,
        qp_requests_http: 1,
        qp_cache_hits: 0,
        features: vec![
            CatalogFeatureSummary {
                feature_id: "f1".into(),
                total_tiles: 10,
                dates_available: 3,
                best_coverage_ratio: 1.0,
            },
            CatalogFeatureSummary {
                feature_id: "f2".into(),
                total_tiles: 10,
                dates_available: 0,
                best_coverage_ratio: 0.0,
            },
        ],
        entries: vec![
            make_entry("f1", ImagerySource::GoogleEarth, "2024-06-01", 1.0),
            make_entry("f1", ImagerySource::GoogleEarth, "2023-05-01", 0.9),
            make_entry("f1", ImagerySource::GoogleEarth, "2022-04-01", 0.4), // below 0.8
        ],
    };

    let wayback_cat = CatalogReport {
        source: ImagerySource::EsriWayback,
        zoom: 16,
        feature_count: 2,
        total_tiles_unique: 20,
        qp_requests_http: 0,
        qp_cache_hits: 0,
        features: vec![
            CatalogFeatureSummary {
                feature_id: "f1".into(),
                total_tiles: 10,
                dates_available: 1,
                best_coverage_ratio: 1.0,
            },
            CatalogFeatureSummary {
                feature_id: "f2".into(),
                total_tiles: 10,
                dates_available: 2,
                best_coverage_ratio: 1.0,
            },
        ],
        entries: vec![
            make_entry("f1", ImagerySource::EsriWayback, "2024-01-15", 1.0),
            make_entry("f2", ImagerySource::EsriWayback, "2024-07-01", 1.0),
            make_entry("f2", ImagerySource::EsriWayback, "2023-08-01", 1.0),
        ],
    };

    google_cat.merge(wayback_cat);
    assert_eq!(google_cat.source, ImagerySource::All);

    // 1. LatestN { n: 2, min_coverage: 0.8 }:
    //    - f1 gets 2 Google dates (2024-06-01, 2023-05-01; 2022-04-01 filtered out by cov<0.8)
    //    - f2 has 0 Google dates -> automatically falls back to 2 Wayback dates!
    let rules = vec![FeatureSelectionRule::global(SelectionRule::LatestN {
        n: 2,
        min_coverage: 0.8,
    })];
    let tasks = compile_selection(
        &google_cat,
        &features,
        &rules,
        tmp.path(),
        &DownloadOptions::default(),
    )
    .unwrap();
    assert_eq!(tasks.len(), 4);
    let f1_tasks: Vec<_> = tasks.iter().filter(|t| t.id.starts_with("f1@")).collect();
    let f2_tasks: Vec<_> = tasks.iter().filter(|t| t.id.starts_with("f2@")).collect();
    assert_eq!(f1_tasks.len(), 2);
    assert!(
        f1_tasks
            .iter()
            .all(|t| t.source == ImagerySource::GoogleEarth)
    );
    assert_eq!(f2_tasks.len(), 2);
    assert!(
        f2_tasks
            .iter()
            .all(|t| t.source == ImagerySource::EsriWayback)
    );

    // 2. LatestN { n: 3, min_coverage: 0.8 } on f1 fills 2 from Google + 1 remaining slot from Wayback!
    let fill_rules = vec![FeatureSelectionRule::for_feature(
        "f1",
        SelectionRule::LatestN {
            n: 3,
            min_coverage: 0.8,
        },
    )];
    let fill_tasks = compile_selection_with_preferred_source(
        &google_cat,
        &features,
        &fill_rules,
        tmp.path(),
        &DownloadOptions::default(),
        ImagerySource::GoogleEarth,
    )
    .unwrap();
    assert_eq!(fill_tasks.len(), 3);
    assert_eq!(
        fill_tasks
            .iter()
            .filter(|t| t.source == ImagerySource::GoogleEarth)
            .count(),
        2
    );
    assert_eq!(
        fill_tasks
            .iter()
            .filter(|t| t.source == ImagerySource::EsriWayback)
            .count(),
        1
    );

    // 3. Yearly rule prefers Google when present (f1 2024 -> Google 2024-06-01), falls back to Wayback (f2 2024 -> Wayback 2024-07-01).
    let yearly_rules = vec![FeatureSelectionRule::global(SelectionRule::Yearly {
        from_year: 2024,
        to_year: 2024,
        season_from: None,
        season_to: None,
        pick: WindowPick::Latest,
        min_coverage: 0.8,
    })];
    let yearly_tasks = compile_selection(
        &google_cat,
        &features,
        &yearly_rules,
        tmp.path(),
        &DownloadOptions::default(),
    )
    .unwrap();
    assert_eq!(yearly_tasks.len(), 2);
    let f1_2024 = yearly_tasks
        .iter()
        .find(|t| t.id.starts_with("f1@"))
        .unwrap();
    let f2_2024 = yearly_tasks
        .iter()
        .find(|t| t.id.starts_with("f2@"))
        .unwrap();
    assert_eq!(f1_2024.source, ImagerySource::GoogleEarth);
    assert_eq!(f2_2024.source, ImagerySource::EsriWayback);
}
