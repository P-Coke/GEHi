use flate2::Compression as FlateCompression;
use flate2::write::ZlibEncoder;
use gehi_core::{
    Aoi, AvailabilityOptions, BBox, BatchDownloadTask, BigTiffMode, CacheClearScope, CacheConfig,
    CacheMode, Compression, DateMatchPolicy, DownloadOptions, DumpOptions, EgressConfig,
    EngineConfig, ErrorCode, GehiEngine, KeyholeTile, Keystream, PackedDate, ProgressEvent,
    ResampleMode, ResolveOptions, RgbTile, TILE_SIZE,
};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tiff_core::{ByteOrder, Compression as TiffCompression, Predictor};
use tiff_writer::JpegOptions;
use tiff_writer::compress::{BlockEncodingOptions, compress_block};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Minimal Proto2 + Zlib + Keyhole XOR + Synthetic JPEG Fixture Builders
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
    default_imagery_epoch: u32,
    dated: Vec<MockDatedEntry>,
}

fn build_mock_packet(ks: &Keystream, packet_epoch: u32, nodes: &[MockNodeSpec]) -> Vec<u8> {
    let mut pkt = Vec::new();
    push_varint_field(1, u64::from(packet_epoch), &mut pkt);

    for node in nodes {
        let subindex = KeyholeTile::subindex(&node.path).expect("valid mock node path");
        let mut node_proto = Vec::new();
        if node.cache_node_epoch > 0 {
            push_varint_field(2, u64::from(node.cache_node_epoch), &mut node_proto);
        }

        // Layer type 0: default IMAGERY layer (for provider == 0 fallback)
        if node.default_imagery_epoch > 0 {
            let mut layer0 = Vec::new();
            push_varint_field(1, 0, &mut layer0);
            push_varint_field(2, u64::from(node.default_imagery_epoch), &mut layer0);
            push_bytes_field(3, &layer0, &mut node_proto);
        }

        // Layer type 3: IMAGERY_HISTORY dated tiles
        if !node.dated.is_empty() {
            let mut dates_layer = Vec::new();
            for d in &node.dated {
                let mut dt = Vec::new();
                push_varint_field(1, u64::from(d.date.0), &mut dt);
                push_varint_field(2, u64::from(d.epoch), &mut dt);
                push_varint_field(3, u64::from(d.provider), &mut dt);
                push_bytes_field(1, &dt, &mut dates_layer);
            }
            let mut layer3 = Vec::new();
            push_varint_field(1, 3, &mut layer3);
            push_bytes_field(4, &dates_layer, &mut layer3);
            push_bytes_field(3, &layer3, &mut node_proto);
        }

        let mut group = Vec::new();
        push_varint_field(3, u64::from(subindex), &mut group);
        push_bytes_field(4, &node_proto, &mut group);
        push_group_field(2, &group, &mut pkt);
    }

    let packed = pack_zlib(&pkt);
    encrypt_with_keystream(ks, &packed)
}

fn make_solid_jpeg(r: u8, g: u8, b: u8) -> Vec<u8> {
    let rgb = RgbTile::solid(r, g, b);
    encode_rgb_jpeg(rgb.as_slice())
}

fn make_quadrant_jpeg(nw: [u8; 3], ne: [u8; 3], sw: [u8; 3], se: [u8; 3]) -> Vec<u8> {
    let mut data = vec![0u8; TILE_SIZE * TILE_SIZE * 3];
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let color = match (x < 128, y < 128) {
                (true, true) => nw,
                (false, true) => ne,
                (true, false) => sw,
                (false, false) => se,
            };
            let idx = (y * TILE_SIZE + x) * 3;
            data[idx..idx + 3].copy_from_slice(&color);
        }
    }
    encode_rgb_jpeg(&data)
}

fn encode_rgb_jpeg(rgb: &[u8]) -> Vec<u8> {
    let opts = JpegOptions { quality: 95 };
    compress_block(
        rgb,
        BlockEncodingOptions {
            byte_order: ByteOrder::LittleEndian,
            compression: TiffCompression::Jpeg,
            predictor: Predictor::None,
            samples_per_pixel: 3,
            row_width_pixels: TILE_SIZE,
            jpeg_options: Some(&opts),
            jpeg_sampling: Some([2, 2]),
            deflate_level: None,
        },
        0,
    )
    .expect("encode mock JPEG")
}

// ---------------------------------------------------------------------------
// Mock HTTP Server for Keyhole Endpoints
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum MockResponse {
    Ok {
        content_type: &'static str,
        last_modified: Option<&'static str>,
        body: Vec<u8>,
    },
    Status(u16, &'static str),
}

struct MockStats {
    dbroot_hits: AtomicUsize,
    qp_hits: Mutex<HashMap<String, usize>>,
    tile_hits: Mutex<HashMap<String, usize>>,
    total_qp_hits: AtomicUsize,
    total_tile_hits: AtomicUsize,
    default_layer_hits: AtomicUsize,
    historical_layer_hits: AtomicUsize,
}

impl MockStats {
    fn new() -> Self {
        Self {
            dbroot_hits: AtomicUsize::new(0),
            qp_hits: Mutex::new(HashMap::new()),
            tile_hits: Mutex::new(HashMap::new()),
            total_qp_hits: AtomicUsize::new(0),
            total_tile_hits: AtomicUsize::new(0),
            default_layer_hits: AtomicUsize::new(0),
            historical_layer_hits: AtomicUsize::new(0),
        }
    }

    fn reset(&self) {
        self.dbroot_hits.store(0, Ordering::SeqCst);
        self.total_qp_hits.store(0, Ordering::SeqCst);
        self.total_tile_hits.store(0, Ordering::SeqCst);
        self.default_layer_hits.store(0, Ordering::SeqCst);
        self.historical_layer_hits.store(0, Ordering::SeqCst);
        self.qp_hits.lock().unwrap().clear();
        self.tile_hits.lock().unwrap().clear();
    }

    fn qp_hit_count(&self, path_and_query: &str) -> usize {
        *self
            .qp_hits
            .lock()
            .unwrap()
            .get(path_and_query)
            .unwrap_or(&0)
    }

    fn tile_hit_count(&self, path_and_query: &str) -> usize {
        *self
            .tile_hits
            .lock()
            .unwrap()
            .get(path_and_query)
            .unwrap_or(&0)
    }
}

struct MockKeyholeServer {
    base_url: String,
    stats: Arc<MockStats>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockKeyholeServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_mock_keyhole_server(routes: HashMap<String, MockResponse>) -> MockKeyholeServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let routes = Arc::new(routes);
    let stats = Arc::new(MockStats::new());
    let stats_srv = Arc::clone(&stats);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let routes = Arc::clone(&routes);
            let stats = Arc::clone(&stats_srv);

            tokio::spawn(async move {
                let mut req_buf = Vec::with_capacity(1024);
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() > 16_384 {
                        break;
                    }
                }

                let req_str = String::from_utf8_lossy(&req_buf);
                let first_line = req_str.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");

                let mut ims_header: Option<String> = None;
                for line in req_str.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("if-modified-since")
                    {
                        ims_header = Some(v.trim().to_owned());
                    }
                }

                // Record categorized request counters.
                if target.starts_with("/dbRoot.v5") {
                    stats.dbroot_hits.fetch_add(1, Ordering::SeqCst);
                } else if target.contains("qp-") {
                    stats.total_qp_hits.fetch_add(1, Ordering::SeqCst);
                    *stats
                        .qp_hits
                        .lock()
                        .unwrap()
                        .entry(target.to_owned())
                        .or_insert(0) += 1;
                } else if target.contains("f1-") {
                    stats.total_tile_hits.fetch_add(1, Ordering::SeqCst);
                    if target.contains("db=tm&") {
                        stats.historical_layer_hits.fetch_add(1, Ordering::SeqCst);
                    } else {
                        stats.default_layer_hits.fetch_add(1, Ordering::SeqCst);
                    }
                    *stats
                        .tile_hits
                        .lock()
                        .unwrap()
                        .entry(target.to_owned())
                        .or_insert(0) += 1;
                }

                let resp = routes
                    .get(target)
                    .cloned()
                    .unwrap_or(MockResponse::Status(404, "Not Found"));

                match resp {
                    MockResponse::Ok {
                        content_type,
                        last_modified,
                        body,
                    } => {
                        if let (Some(lm), Some(ims)) = (last_modified, ims_header.as_deref())
                            && lm == ims
                        {
                            let raw = "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(raw.as_bytes()).await;
                            let _ = stream.shutdown().await;
                            return;
                        }
                        let mut hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        if let Some(lm) = last_modified {
                            hdr.push_str(&format!("Last-Modified: {lm}\r\n"));
                        }
                        hdr.push_str("\r\n");
                        let _ = stream.write_all(hdr.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                    }
                    MockResponse::Status(code, reason) => {
                        let raw = format!(
                            "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(raw.as_bytes()).await;
                    }
                }
                let _ = stream.shutdown().await;
            });
        }
    });

    MockKeyholeServer {
        base_url: format!("http://{addr}"),
        stats,
        handle,
    }
}

// ---------------------------------------------------------------------------
// Standard Rich Multi-Level Keyhole World Fixture
// ---------------------------------------------------------------------------

struct StandardWorld {
    server: MockKeyholeServer,
    d_2020: PackedDate,
    d_2022: PackedDate,
    d_2024: PackedDate,
}

async fn build_standard_world() -> StandardWorld {
    // 24-byte XOR key (valid Keyhole key length: >=24 and multiple of 8).
    let key: Vec<u8> = (0u8..24)
        .map(|i| i.wrapping_mul(17).wrapping_add(5))
        .collect();
    let ks = Keystream::from_key(&key).unwrap();

    let d_2020 = PackedDate::parse_iso("2020-05-01").unwrap();
    let d_2022 = PackedDate::parse_iso("2022-08-10").unwrap();
    let d_2024 = PackedDate::parse_iso("2024-03-20").unwrap();

    let dbroot_bytes = build_mock_dbroot(&key, 100, &[(1, "Maxar Technologies"), (2, "Airbus DS")]);

    // Root packet "0" (levels 0..=3):
    // - "030" (L2): has 2020-05-01
    // - "0301" (L3): cache_node_epoch = 200, default_imagery_epoch = 350, dates 2020 & 2022 (provider 0)
    // - "0302" (L3): cache_node_epoch = 0 (pruned branch!)
    let pkt_root = build_mock_packet(
        &ks,
        100,
        &[
            MockNodeSpec {
                path: "030".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![MockDatedEntry {
                    date: d_2020,
                    epoch: 101,
                    provider: 1,
                }],
            },
            MockNodeSpec {
                path: "0301".into(),
                cache_node_epoch: 200,
                default_imagery_epoch: 350,
                dated: vec![
                    MockDatedEntry {
                        date: d_2020,
                        epoch: 301,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d_2022,
                        epoch: 0,
                        provider: 0, // default layer -> epoch 350 on kh.google.com!
                    },
                ],
            },
            MockNodeSpec {
                path: "0302".into(),
                cache_node_epoch: 0, // early pruned!
                default_imagery_epoch: 0,
                dated: vec![],
            },
        ],
    );

    // Wave-1 packet "0301" (levels 4..=7):
    // - "03013" (L4): has 2020 & 2024
    // - "030132" (L5): parent tile with 2020 (p=1), 2022 (p=0 default epoch 555!), 2024 (p=2)
    // - "0301320" (L6 SW): 2022 (p=0 default epoch 650!), 2024 (p=1 epoch 601)
    // - "0301321" (L6 SE): 2022 (p=1 epoch 604), 2024 (p=2 epoch 603)
    // - "0301322" (L6 NE): 2020 only (missing 2024 -> falls back to parent "030132" when fallback>=1)
    // - "0301323" (L6 NW): OMITTED (missing node -> falls back to parent "030132" or alpha=0)
    // - "030133" (L5): 4-quadrant parent tile with 2024 (p=1 epoch 701); ALL 4 L6 children omitted!
    // - "03013203" (L7): cache_node_epoch = 400 -> links to wave-2 packet "03013203"
    let pkt_0301 = build_mock_packet(
        &ks,
        200,
        &[
            MockNodeSpec {
                path: "03013".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![
                    MockDatedEntry {
                        date: d_2020,
                        epoch: 401,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d_2024,
                        epoch: 402,
                        provider: 2,
                    },
                ],
            },
            MockNodeSpec {
                path: "030132".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 555,
                dated: vec![
                    MockDatedEntry {
                        date: d_2020,
                        epoch: 501,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d_2022,
                        epoch: 0,
                        provider: 0, // default layer -> epoch 555
                    },
                    MockDatedEntry {
                        date: d_2024,
                        epoch: 503,
                        provider: 2,
                    },
                ],
            },
            MockNodeSpec {
                path: "0301320".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 650,
                dated: vec![
                    MockDatedEntry {
                        date: d_2022,
                        epoch: 0,
                        provider: 0, // default layer -> epoch 650
                    },
                    MockDatedEntry {
                        date: d_2024,
                        epoch: 601,
                        provider: 1,
                    },
                ],
            },
            MockNodeSpec {
                path: "0301321".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![
                    MockDatedEntry {
                        date: d_2022,
                        epoch: 604,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d_2024,
                        epoch: 603,
                        provider: 2,
                    },
                ],
            },
            MockNodeSpec {
                path: "0301322".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![MockDatedEntry {
                    date: d_2020,
                    epoch: 605,
                    provider: 1,
                }],
            },
            MockNodeSpec {
                path: "030133".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![MockDatedEntry {
                    date: d_2024,
                    epoch: 701,
                    provider: 1,
                }],
            },
            MockNodeSpec {
                path: "03013203".into(),
                cache_node_epoch: 400,
                default_imagery_epoch: 0,
                dated: vec![MockDatedEntry {
                    date: d_2024,
                    epoch: 750,
                    provider: 1,
                }],
            },
        ],
    );

    // Wave-2 packet "03013203" (levels 8..=11):
    let pkt_03013203 = build_mock_packet(
        &ks,
        400,
        &[MockNodeSpec {
            path: "030132030".into(),
            cache_node_epoch: 0,
            default_imagery_epoch: 0,
            dated: vec![
                MockDatedEntry {
                    date: d_2022,
                    epoch: 802,
                    provider: 2,
                },
                MockDatedEntry {
                    date: d_2024,
                    epoch: 801,
                    provider: 1,
                },
            ],
        }],
    );

    let mut routes: HashMap<String, MockResponse> = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: Some("Mon, 01 Jan 2026 00:00:00 GMT"),
            body: dbroot_bytes,
        },
    );
    routes.insert(
        "/flatfile?db=tm&qp-0-q.100".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: pkt_root,
        },
    );
    routes.insert(
        "/flatfile?db=tm&qp-0301-q.200".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: pkt_0301,
        },
    );
    routes.insert(
        "/flatfile?db=tm&qp-03013203-q.400".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: pkt_03013203,
        },
    );

    // Register encrypted 256x256 JPEGs for all tile endpoints:
    let add_hist_tile = |routes: &mut HashMap<String, MockResponse>,
                         path: &str,
                         epoch: u32,
                         date: PackedDate,
                         jpeg: Vec<u8>| {
        let key_url = format!("/flatfile?db=tm&f1-{path}-i.{epoch}-{}", date.to_hex());
        routes.insert(
            key_url,
            MockResponse::Ok {
                content_type: "image/jpeg",
                last_modified: None,
                body: encrypt_with_keystream(&ks, &jpeg),
            },
        );
    };
    let add_default_tile =
        |routes: &mut HashMap<String, MockResponse>, path: &str, epoch: u32, jpeg: Vec<u8>| {
            let key_url = format!("/flatfile?f1-{path}-i.{epoch}");
            routes.insert(
                key_url,
                MockResponse::Ok {
                    content_type: "image/jpeg",
                    last_modified: None,
                    body: encrypt_with_keystream(&ks, &jpeg),
                },
            );
        };

    // Parent "030132" tiles
    add_hist_tile(
        &mut routes,
        "030132",
        501,
        d_2020,
        make_solid_jpeg(100, 110, 120),
    );
    add_default_tile(&mut routes, "030132", 555, make_solid_jpeg(130, 140, 150));
    add_hist_tile(
        &mut routes,
        "030132",
        503,
        d_2024,
        make_quadrant_jpeg([200, 30, 30], [30, 200, 30], [30, 30, 200], [200, 200, 30]),
    );

    // Children of "030132"
    add_default_tile(&mut routes, "0301320", 650, make_solid_jpeg(40, 180, 220));
    add_hist_tile(
        &mut routes,
        "0301320",
        601,
        d_2024,
        make_solid_jpeg(210, 60, 60),
    );
    add_hist_tile(
        &mut routes,
        "0301321",
        604,
        d_2022,
        make_solid_jpeg(60, 210, 80),
    );
    add_hist_tile(
        &mut routes,
        "0301321",
        603,
        d_2024,
        make_solid_jpeg(60, 80, 210),
    );
    add_hist_tile(
        &mut routes,
        "0301322",
        605,
        d_2020,
        make_solid_jpeg(190, 190, 60),
    );

    // Parent "030133" 4-quadrant tile (shared by all 4 L6 children!)
    add_hist_tile(
        &mut routes,
        "030133",
        701,
        d_2024,
        make_quadrant_jpeg(
            [220, 20, 20],  // NW -> child '3' ("0301333")
            [20, 220, 20],  // NE -> child '2' ("0301332")
            [20, 20, 220],  // SW -> child '0' ("0301330")
            [220, 220, 20], // SE -> child '1' ("0301331")
        ),
    );

    // Level-4 and Level-8 tiles for XYZ & raw tile tests
    add_hist_tile(
        &mut routes,
        "03013",
        402,
        d_2024,
        make_solid_jpeg(80, 150, 220),
    );
    add_hist_tile(
        &mut routes,
        "03013203",
        750,
        d_2024,
        make_solid_jpeg(90, 160, 210),
    );
    add_hist_tile(
        &mut routes,
        "030132030",
        801,
        d_2024,
        make_solid_jpeg(180, 100, 40),
    );
    add_hist_tile(
        &mut routes,
        "030132030",
        802,
        d_2022,
        make_solid_jpeg(40, 100, 180),
    );

    let server = spawn_mock_keyhole_server(routes).await;
    StandardWorld {
        server,
        d_2020,
        d_2022,
        d_2024,
    }
}

fn make_engine(base_url: &str, cache_dir: &Path, mode: CacheMode) -> GehiEngine {
    let cfg = EngineConfig {
        cache: CacheConfig {
            dir: cache_dir.to_path_buf(),
            mode,
            ..CacheConfig::default()
        },
        egresses: vec![EgressConfig {
            name: "mock".into(),
            proxy_url: None,
            connections: 2,
            min_concurrency: 4,
            initial_concurrency: 16,
            max_concurrency: 64,
            max_rps: None,
        }],
        timeout_secs: 10,
        max_retries: 1,
        default_max_tiles: Some(5000),
        allow_custom_hosts: true,
        base_url_override: Some(base_url.to_owned()),
        disable_system_proxy: true,
        ..EngineConfig::default()
    };
    GehiEngine::new(cfg).expect("create mock GehiEngine")
}

/// Slightly inset bbox inside a tile's footprint so `tiles_for_zoom(level + 1)` yields
/// strictly its 4 children without touching neighboring tiles.
fn inset_bbox(b: BBox, frac: f64) -> BBox {
    let dx = (b.east - b.west) * frac;
    let dy = (b.north - b.south) * frac;
    BBox::new(b.west + dx, b.south + dy, b.east - dx, b.north - dy).unwrap()
}

fn find_gdalinfo() -> Option<PathBuf> {
    if let Some(env_bin) = std::env::var_os("GEHI_TEST_GDAL_BIN") {
        let p = PathBuf::from(env_bin).join(if cfg!(windows) {
            "gdalinfo.exe"
        } else {
            "gdalinfo"
        });
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [PathBuf::from("gdalinfo.exe"), PathBuf::from("gdalinfo")];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        let exe = if cfg!(windows) {
            "gdalinfo.exe"
        } else {
            "gdalinfo"
        };
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_gdalinfo_json(gdalinfo: &Path, tif_path: &Path) -> serde_json::Value {
    let output = Command::new(gdalinfo)
        .arg("-json")
        .arg("-stats")
        .arg(tif_path)
        .output()
        .expect("run gdalinfo");
    assert!(
        output.status.success(),
        "gdalinfo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid gdalinfo json")
}

// ===========================================================================
// Test 1: query_point (Multi-zoom, Zero Duplicate Packet Requests)
// ===========================================================================

#[tokio::test]
async fn e2e_query_point_multi_zoom_zero_duplicate_packets() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&world.server.base_url, tmp.path(), CacheMode::MetaOnly);

    // Center of L8 tile "030132030" traverses root "0" -> wave1 "0301" -> wave2 "03013203".
    let leaf = KeyholeTile::from_path("030132030").unwrap();
    let (lon, lat) = leaf.center();

    let res = engine.query_point(lon, lat, 2, 8, 1).await.unwrap();
    assert_eq!(res.per_zoom.len(), 7);
    assert_eq!(res.qp_requests_http, 3);
    assert_eq!(res.qp_packets_unique, 3);
    assert_eq!(world.server.stats.total_qp_hits.load(Ordering::SeqCst), 3);
    assert_eq!(
        world
            .server
            .stats
            .qp_hit_count("/flatfile?db=tm&qp-0-q.100"),
        1
    );
    assert_eq!(
        world
            .server
            .stats
            .qp_hit_count("/flatfile?db=tm&qp-0301-q.200"),
        1
    );
    assert_eq!(
        world
            .server
            .stats
            .qp_hit_count("/flatfile?db=tm&qp-03013203-q.400"),
        1
    );
    assert_eq!(
        world.server.stats.total_tile_hits.load(Ordering::SeqCst),
        0,
        "query_point must make zero imagery tile requests"
    );

    assert_eq!(
        res.all_dates,
        vec!["2020-05-01", "2022-08-10", "2024-03-20"]
    );
    let z8 = res.per_zoom.iter().find(|z| z.zoom == 8).unwrap();
    assert_eq!(z8.tile_path, "030132030");
    assert_eq!(z8.dates, vec!["2022-08-10", "2024-03-20"]);

    // Second query_point on the same point hits in-memory parsed packet cache -> 0 new HTTP requests!
    let res2 = engine.query_point(lon, lat, 2, 8, 1).await.unwrap();
    assert_eq!(res2.qp_requests_http, 0);
    assert!(res2.qp_cache_hits >= 3);
    assert_eq!(world.server.stats.total_qp_hits.load(Ordering::SeqCst), 3);

    // Doctor & provider copyright check
    let doc = engine.doctor().await.unwrap();
    assert!(doc.healthy);
    assert_eq!(doc.dbroot.as_ref().unwrap().quadtree_version, 100);
    assert_eq!(
        engine.provider_copyright(1).as_deref(),
        Some("Maxar Technologies")
    );
    assert_eq!(engine.provider_copyright(2).as_deref(), Some("Airbus DS"));
}

// ===========================================================================
// Test 2: query_availability (Coverage Ratios, Polygon Filter, GeoJSON)
// ===========================================================================

#[tokio::test]
async fn e2e_query_availability_coverage_and_polygon_filter() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&world.server.base_url, tmp.path(), CacheMode::MetaOnly);

    // 2x2 children of "030132" at zoom 6:
    // - "0301320" (SW): 2022, 2024
    // - "0301321" (SE): 2022, 2024
    // - "0301322" (NE): 2020
    // - "0301323" (NW): missing
    let parent = KeyholeTile::from_path("030132").unwrap();
    let bbox_aoi = Aoi::from_bbox(inset_bbox(parent.bounds(), 0.05));

    let avail = engine
        .query_availability(
            &bbox_aoi,
            6,
            &AvailabilityOptions {
                fallback_levels: 0,
                include_geojson: true,
                start_date: None,
                end_date: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(avail.total_tiles, 4);
    assert_eq!(avail.tiles_with_data, 3);
    assert_eq!(world.server.stats.total_tile_hits.load(Ordering::SeqCst), 0);

    let find_date = |iso: &str| avail.dates.iter().find(|d| d.date == iso).unwrap();
    assert_eq!(find_date("2020-05-01").tile_count, 1);
    assert!((find_date("2020-05-01").coverage_ratio - 0.25).abs() < 1e-9);
    assert_eq!(find_date("2022-08-10").tile_count, 2);
    assert!((find_date("2022-08-10").coverage_ratio - 0.50).abs() < 1e-9);
    assert_eq!(find_date("2024-03-20").tile_count, 2);
    assert!((find_date("2024-03-20").coverage_ratio - 0.50).abs() < 1e-9);

    let gj = avail.geojson.expect("GeoJSON FeatureCollection requested");
    assert_eq!(gj["type"], "FeatureCollection");
    assert_eq!(gj["features"].as_array().unwrap().len(), 4);

    // Polygon AOI covering ONLY the southern half (SW + SE children "0301320" & "0301321")
    let pb = parent.bounds();
    let mid_lat = (pb.south + pb.north) * 0.5;
    let dx = (pb.east - pb.west) * 0.1;
    let dy = (pb.north - pb.south) * 0.1;
    let south_poly_wkt = format!(
        "POLYGON(({} {}, {} {}, {} {}, {} {}, {} {}))",
        pb.west + dx,
        pb.south + dy,
        pb.east - dx,
        pb.south + dy,
        pb.east - dx,
        mid_lat - dy,
        pb.west + dx,
        mid_lat - dy,
        pb.west + dx,
        pb.south + dy,
    );
    let poly_aoi = Aoi::from_wkt_str(&south_poly_wkt).unwrap();

    let poly_avail = engine
        .query_availability(&poly_aoi, 6, &AvailabilityOptions::default())
        .await
        .unwrap();
    assert_eq!(poly_avail.total_tiles, 2);
    assert_eq!(poly_avail.tiles_with_data, 2);
    let d24 = poly_avail
        .dates
        .iter()
        .find(|d| d.date == "2024-03-20")
        .unwrap();
    assert!((d24.coverage_ratio - 1.0).abs() < 1e-9);
}

// ===========================================================================
// Test 3: plan_download (0 Imagery HTTP, dedup_saved, GEHI_BUDGET_EXCEEDED)
// ===========================================================================

#[tokio::test]
async fn e2e_plan_download_dedup_and_budget_guardrail() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&world.server.base_url, tmp.path(), CacheMode::MetaOnly);

    // 4 L6 children of "030133" all missing at L6 -> all fall back to parent "030133"!
    let parent = KeyholeTile::from_path("030133").unwrap();
    let aoi = Aoi::from_bbox(inset_bbox(parent.bounds(), 0.05));

    let opts = DownloadOptions {
        target_date: Some(world.d_2024),
        match_policy: DateMatchPolicy::Exact,
        fallback_levels: 1,
        ..DownloadOptions::default()
    };

    let plan = engine.plan_download(&aoi, 6, &opts).await.unwrap();
    assert_eq!(
        world.server.stats.total_tile_hits.load(Ordering::SeqCst),
        0,
        "plan_download must issue 0 imagery HTTP requests"
    );
    assert_eq!(plan.total_tiles, 4);
    assert_eq!(plan.resolved_tiles, 4);
    assert_eq!(plan.missing_tiles, 0);
    assert_eq!(plan.unique_urls, 1);
    assert_eq!(plan.dedup_saved, 3);
    assert_eq!(plan.network_tiles, 1);
    assert_eq!(plan.fallback_zoom_tiles, 4);
    assert!((plan.exact_date_ratio - 1.0).abs() < 1e-9);
    assert_eq!(plan.actual_dates, vec!["2024-03-20"]);
    assert!(!plan.budget_exceeded);

    // Guardrail test: max_tiles = 2 on a 4-tile AOI MUST fail with GEHI_BUDGET_EXCEEDED
    // BEFORE downloading any imagery!
    let mut strict_opts = opts.clone();
    strict_opts.max_tiles = Some(2);
    let strict_plan = engine.plan_download(&aoi, 6, &strict_opts).await.unwrap();
    assert!(strict_plan.budget_exceeded);
    assert_eq!(strict_plan.recommended_zoom, Some(5));

    let out_tif = tmp.path().join("blocked.tif");
    let err = engine
        .download_geotiff(&aoi, 6, &out_tif, &strict_opts, None, None)
        .await
        .expect_err("must reject when total_tiles > max_tiles");
    assert_eq!(err.code, ErrorCode::BudgetExceeded);
    assert_eq!(err.code.as_str(), "GEHI_BUDGET_EXCEEDED");
    let details = err.details.expect("BudgetExceeded must include details");
    assert_eq!(details["estimated_tiles"], 4);
    assert_eq!(details["max_tiles"], 2);
    assert_eq!(details["recommended_zoom"], 5);
    assert!(!out_tif.exists());
    assert_eq!(
        world.server.stats.total_tile_hits.load(Ordering::SeqCst),
        0,
        "budget guardrail must fire before any imagery HTTP request"
    );
}

// ===========================================================================
// Test 4: download_geotiff (RGB, RGBA, gdalinfo, Parent Fallback 1 URL,
//         provider==0 Default Layer, Provenance, MetaOnly vs Full Cache)
// ===========================================================================

#[tokio::test]
async fn e2e_download_geotiff_rgb_rgba_fallback_default_layer_and_cache_modes() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let cache_meta_dir = tmp.path().join("cache_meta");
    let engine = make_engine(&world.server.base_url, &cache_meta_dir, CacheMode::MetaOnly);

    // 1. Parent quadrant fallback sharing 1 URL across all 4 children ("0301330..3" -> "030133")
    let p33 = KeyholeTile::from_path("030133").unwrap();
    let aoi_p33 = Aoi::from_bbox(inset_bbox(p33.bounds(), 0.05));
    let rgb_tif = tmp.path().join("p33_rgb.tif");
    let preview_png = tmp.path().join("p33_preview.png");
    let progress_events = Arc::new(Mutex::new(Vec::<ProgressEvent>::new()));
    let pe_clone = Arc::clone(&progress_events);

    let report = engine
        .download_geotiff(
            &aoi_p33,
            6,
            &rgb_tif,
            &DownloadOptions {
                target_date: Some(world.d_2024),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                compression: Compression::Deflate,
                alpha: false,
                bigtiff: BigTiffMode::Auto,
                world_file: true,
                preview_png: Some(preview_png.clone()),
                preview_max_edge: 128,
                write_provenance: true,
                ..DownloadOptions::default()
            },
            None,
            Some(Arc::new(move |ev| {
                pe_clone.lock().unwrap().push(ev);
            })),
        )
        .await
        .unwrap();

    assert!(rgb_tif.is_file());
    assert!(report.world_file_path.as_ref().unwrap().is_file());
    assert!(preview_png.is_file());
    let prov_path = report.provenance_path.as_ref().unwrap();
    assert!(prov_path.is_file());
    assert_eq!(report.total_tiles, 4);
    assert_eq!(report.unique_urls, 1);
    assert_eq!(report.dedup_saved, 3);
    assert_eq!(report.fallback_zoom_tiles, 4);
    assert_eq!(report.downloaded_tiles, 1);
    assert_eq!(
        world.server.stats.total_tile_hits.load(Ordering::SeqCst),
        1,
        "all 4 fallback children must share strictly 1 HTTP request for parent '030133'"
    );
    assert_eq!(
        report.provenance.providers.get(&1).map(String::as_str),
        Some("Maxar Technologies")
    );
    assert!(!progress_events.lock().unwrap().is_empty());

    // MetaOnly default check: meta.sqlite MUST exist, tiles.sqlite MUST NOT exist!
    assert!(cache_meta_dir.join("meta.sqlite").is_file());
    assert!(
        !cache_meta_dir.join("tiles.sqlite").exists(),
        "MetaOnly default mode MUST NOT create tiles.sqlite on disk"
    );

    // 2. 4-band RGBA + provider == 0 default layer + missing tile (alpha=0)
    // "030132" children at zoom 6 for date 2022-08-10 (Exact, fallback_levels = 0):
    // - "0301320" (SW): provider == 0 -> hits /flatfile?f1-0301320-i.650 (default layer!)
    // - "0301321" (SE): provider == 1 -> hits /flatfile?db=tm&f1-0301321-i.604-...
    // - "0301322" (NE) & "0301323" (NW): missing for 2022-08-10 -> alpha=0!
    world.server.stats.reset();
    let p32 = KeyholeTile::from_path("030132").unwrap();
    let aoi_p32 = Aoi::from_bbox(inset_bbox(p32.bounds(), 0.05));
    let rgba_tif = tmp.path().join("p32_rgba_2022.tif");

    let rgba_report = engine
        .download_geotiff(
            &aoi_p32,
            6,
            &rgba_tif,
            &DownloadOptions {
                target_date: Some(world.d_2022),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 0,
                alpha: true,
                ..DownloadOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(rgba_report.bands, 4);
    assert_eq!(rgba_report.resolved_tiles, 2);
    assert_eq!(rgba_report.missing_tiles, 2);
    assert_eq!(
        world.server.stats.default_layer_hits.load(Ordering::SeqCst),
        1,
        "provider==0 tile '0301320' must fetch from default layer endpoint without db=tm"
    );
    assert_eq!(
        world
            .server
            .stats
            .historical_layer_hits
            .load(Ordering::SeqCst),
        1
    );
    assert_eq!(
        world
            .server
            .stats
            .tile_hit_count("/flatfile?f1-0301320-i.650"),
        1
    );

    // GDAL verification via gdalinfo (if installed on machine)
    if let Some(gdalinfo) = find_gdalinfo() {
        let info_rgb = run_gdalinfo_json(&gdalinfo, &rgb_tif);
        assert_eq!(info_rgb["bands"].as_array().unwrap().len(), 3);
        let wkt = info_rgb["coordinateSystem"]["wkt"].as_str().unwrap();
        assert!(wkt.contains("4326") && wkt.contains("WGS 84"));

        let info_rgba = run_gdalinfo_json(&gdalinfo, &rgba_tif);
        let bands = info_rgba["bands"].as_array().unwrap();
        assert_eq!(bands.len(), 4);
        assert_eq!(bands[3]["colorInterpretation"].as_str().unwrap(), "Alpha");
        assert_eq!(bands[3]["minimum"].as_f64().unwrap(), 0.0);
        assert_eq!(bands[3]["maximum"].as_f64().unwrap(), 255.0);
    }

    // 3. CacheMode::Full repeat run across a cold engine restart -> ZERO HTTP requests!
    let cache_full_dir = tmp.path().join("cache_full");
    world.server.stats.reset();
    let full_tif_1 = tmp.path().join("full_run1.tif");
    {
        let eng_full_1 = make_engine(&world.server.base_url, &cache_full_dir, CacheMode::Full);
        let r1 = eng_full_1
            .download_geotiff(
                &aoi_p33,
                6,
                &full_tif_1,
                &DownloadOptions {
                    target_date: Some(world.d_2024),
                    match_policy: DateMatchPolicy::Exact,
                    fallback_levels: 1,
                    ..DownloadOptions::default()
                },
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(r1.downloaded_tiles, 1);
    }
    assert!(cache_full_dir.join("meta.sqlite").is_file());
    assert!(cache_full_dir.join("tiles.sqlite").is_file());

    // Cold reopen with fresh GehiEngine on the same CacheMode::Full directory:
    world.server.stats.reset();
    let full_tif_2 = tmp.path().join("full_run2.tif");
    let eng_full_2 = make_engine(&world.server.base_url, &cache_full_dir, CacheMode::Full);
    let r2 = eng_full_2
        .download_geotiff(
            &aoi_p33,
            6,
            &full_tif_2,
            &DownloadOptions {
                target_date: Some(world.d_2024),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                ..DownloadOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(r2.downloaded_tiles, 0);
    assert_eq!(r2.cached_tiles, 4);
    assert_eq!(world.server.stats.dbroot_hits.load(Ordering::SeqCst), 0);
    assert_eq!(world.server.stats.total_qp_hits.load(Ordering::SeqCst), 0);
    assert_eq!(world.server.stats.total_tile_hits.load(Ordering::SeqCst), 0);
}

// ===========================================================================
// Test 5: Tier 2 & 3 (fetch_tiles, fetch_raster_buffer, render_xyz_tile,
//         dump_tiles, download_batch cross-date reuse, low-level APIs)
// ===========================================================================

#[tokio::test]
async fn e2e_mid_low_level_apis_and_batch_cross_date_reuse() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&world.server.base_url, tmp.path(), CacheMode::MetaOnly);

    // 1. resolve_tiles + fetch_tiles with parent fallback quadrant verification
    let p33 = KeyholeTile::from_path("030133").unwrap();
    let aoi_p33 = Aoi::from_bbox(inset_bbox(p33.bounds(), 0.05));
    let plans = engine
        .resolve_tiles(
            &aoi_p33,
            6,
            &ResolveOptions {
                target_date: Some(world.d_2024),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                ..ResolveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(plans.len(), 4);

    let fetched = engine.fetch_tiles(&plans, true).await.unwrap();
    assert_eq!(fetched.len(), 4);
    for item in &fetched {
        let rgb = item.rgb.as_ref().expect("decoded RGB tile");
        let center = rgb.pixel(128, 128);
        // Verify exact Y-flipped quadrant colors from parent "030133"!
        let expected = match item.plan.target_tile.path.as_str() {
            "0301333" => [220u8, 20, 20], // NW = Red
            "0301332" => [20, 220, 20],   // NE = Green
            "0301330" => [20, 20, 220],   // SW = Blue
            "0301331" => [220, 220, 20],  // SE = Yellow
            other => panic!("unexpected tile path {other}"),
        };
        for c in 0..3 {
            assert!(
                (center[c] as i16 - expected[c] as i16).abs() <= 8,
                "quadrant {} channel {c}: got {:?}, expected {:?}",
                item.plan.target_tile.path,
                center,
                expected
            );
        }
    }

    // 2. fetch_raster_buffer (RGBA)
    let buf = engine
        .fetch_raster_buffer(
            &aoi_p33,
            6,
            &DownloadOptions {
                target_date: Some(world.d_2024),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                resample_mode: ResampleMode::Bilinear,
                alpha: true,
                ..DownloadOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(buf.bands, 4);
    assert_eq!(
        buf.data.len(),
        (buf.width as usize) * (buf.height as usize) * 4
    );
    assert_eq!(buf.resolved_tiles, 4);
    assert_eq!(buf.missing_tiles, 0);

    // 3. render_xyz_tile covering "030132" neighborhood
    let p32 = KeyholeTile::from_path("030132").unwrap();
    let (lon, lat) = p32.center();
    let z = 5u8;
    let scale = (1u64 << z) as f64;
    let x = (((lon + 180.0) / 360.0) * scale).floor() as u32;
    let lat_rad = lat.to_radians();
    let y = (((1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI) / 2.0)
        * scale)
        .floor() as u32;
    let xyz = engine
        .render_xyz_tile(world.d_2024, z, x, y, DateMatchPolicy::OnOrBefore)
        .await
        .unwrap();
    assert_eq!(xyz.rgba.len(), TILE_SIZE * TILE_SIZE * 4);
    assert_eq!(&xyz.png_bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert!(xyz.source_tiles >= 1);

    // 4. dump_tiles
    let dump_dir = tmp.path().join("dumped_tiles");
    let dump_report = engine
        .dump_tiles(
            &aoi_p33,
            6,
            &dump_dir,
            &DumpOptions {
                target_date: Some(world.d_2024),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                write_manifest: true,
                ..DumpOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(dump_report.written_tiles, 4);
    assert!(dump_report.manifest_path.as_ref().unwrap().is_file());

    // DateMatchPolicy check using d_2020, d_2022, d_2024 on "030132"
    let mid_date = PackedDate::parse_iso("2021-01-01").unwrap();
    let p32_aoi = Aoi::from_bbox(inset_bbox(p32.bounds(), 0.2));
    let before_plans = engine
        .resolve_tiles(
            &p32_aoi,
            5,
            &ResolveOptions {
                target_date: Some(mid_date),
                match_policy: DateMatchPolicy::CLOSEST_BEFORE,
                ..ResolveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        before_plans[0].record.as_ref().unwrap().packed_date,
        world.d_2020
    );
    let after_plans = engine
        .resolve_tiles(
            &p32_aoi,
            5,
            &ResolveOptions {
                target_date: Some(mid_date),
                match_policy: DateMatchPolicy::CLOSEST_AFTER,
                ..ResolveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        after_plans[0].record.as_ref().unwrap().packed_date,
        world.d_2022
    );

    // Verify RasterGridSpec::bounds() never wraps east == 180.0 to -180.0
    let east_edge_bbox = BBox::new(179.0, 0.0, 180.0, 1.0).unwrap();
    let east_grid = gehi_core::RasterGridSpec::from_bbox(&east_edge_bbox, 12).unwrap();
    assert_eq!(east_grid.bounds().east, 180.0);

    // 5. download_batch cross-date reuse:
    // Fresh engine so we can observe exact HTTP counts across Task 1 (2024) and Task 2 (2022).
    let batch_cache = tmp.path().join("batch_cache");
    let batch_engine = make_engine(&world.server.base_url, &batch_cache, CacheMode::MetaOnly);
    world.server.stats.reset();

    let aoi_p32 = Aoi::from_bbox(inset_bbox(p32.bounds(), 0.05));
    let tasks = vec![
        BatchDownloadTask {
            id: "date-2024".into(),
            aoi: aoi_p32.clone(),
            zoom: 6,
            out_path: tmp.path().join("batch_2024.tif"),
            options: DownloadOptions {
                target_date: Some(world.d_2024),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                ..DownloadOptions::default()
            },
        },
        BatchDownloadTask {
            id: "date-2022".into(),
            aoi: aoi_p32.clone(),
            zoom: 6,
            out_path: tmp.path().join("batch_2022.tif"),
            options: DownloadOptions {
                target_date: Some(world.d_2022),
                match_policy: DateMatchPolicy::Exact,
                fallback_levels: 1,
                ..DownloadOptions::default()
            },
        },
    ];

    let batch_res = batch_engine
        .download_batch(tasks, None, None)
        .await
        .unwrap();
    assert_eq!(batch_res.len(), 2);
    assert!(batch_res[0].report.is_some() && batch_res[0].error.is_none());
    assert!(batch_res[1].report.is_some() && batch_res[1].error.is_none());
    // Across BOTH dates: dbRoot fetched ONCE, qp-0 and qp-0301 fetched ONCE total (0 dupes)!
    assert_eq!(world.server.stats.dbroot_hits.load(Ordering::SeqCst), 1);
    assert_eq!(world.server.stats.total_qp_hits.load(Ordering::SeqCst), 2);

    // 6. Tier 3 low-level APIs + metrics + cache management
    let pkt = batch_engine.get_packet("0", 100).await.unwrap();
    assert!(pkt.nodes.contains_key(&70));
    let raw_jpg = batch_engine
        .fetch_raw_tile("0301320", 650, None, true)
        .await
        .unwrap();
    assert_eq!(&raw_jpg[..2], &[0xFF, 0xD8]);

    let metrics = batch_engine.metrics();
    assert_eq!(metrics.dbroot_fetches, 1);
    assert_eq!(metrics.qp_requests_http, 2);
    assert!(metrics.qp_cache_hits >= 1);
    let stats = batch_engine.cache_stats().await.unwrap();
    assert_eq!(stats.mode, CacheMode::MetaOnly);
    let _ = batch_engine.cache_prune(1024 * 1024).await.unwrap();
    batch_engine
        .cache_clear(CacheClearScope::Negative)
        .await
        .unwrap();
    batch_engine.flush().await.unwrap();
}

// ===========================================================================
// Test 6: Anti-Throttle Rule (NO Cascade on 429) & Corrupt JPEG Recovery
// ===========================================================================

#[tokio::test]
async fn e2e_anti_throttle_never_cascades_and_corrupt_jpeg_falls_back_safely() {
    let key: Vec<u8> = (0u8..24)
        .map(|i| i.wrapping_mul(13).wrapping_add(7))
        .collect();
    let ks = Keystream::from_key(&key).unwrap();

    let d_old = PackedDate::parse_iso("2021-01-01").unwrap();
    let d_new = PackedDate::parse_iso("2024-01-01").unwrap();

    let dbroot_bytes = build_mock_dbroot(&key, 50, &[(1, "TestProvider")]);
    let pkt_root = build_mock_packet(
        &ks,
        50,
        &[
            // Node "0301": primary date (2024) returns HTTP 429 -> MUST NOT cascade to 2021!
            MockNodeSpec {
                path: "0301".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![
                    MockDatedEntry {
                        date: d_old,
                        epoch: 10,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d_new,
                        epoch: 11,
                        provider: 1,
                    },
                ],
            },
            // Node "0302": primary date (2024) returns corrupt truncated JPEG -> MUST NOT cache,
            // and MUST fall back cleanly to valid 2021 JPEG!
            MockNodeSpec {
                path: "0302".into(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![
                    MockDatedEntry {
                        date: d_old,
                        epoch: 20,
                        provider: 1,
                    },
                    MockDatedEntry {
                        date: d_new,
                        epoch: 21,
                        provider: 1,
                    },
                ],
            },
        ],
    );

    let mut routes: HashMap<String, MockResponse> = HashMap::new();
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: dbroot_bytes,
        },
    );
    routes.insert(
        "/flatfile?db=tm&qp-0-q.50".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: pkt_root,
        },
    );

    // "0301" 2024 -> 429 Too Many Requests; 2021 -> valid JPEG
    routes.insert(
        format!("/flatfile?db=tm&f1-0301-i.11-{}", d_new.to_hex()),
        MockResponse::Status(429, "Too Many Requests"),
    );
    let url_0301_old = format!("/flatfile?db=tm&f1-0301-i.10-{}", d_old.to_hex());
    routes.insert(
        url_0301_old.clone(),
        MockResponse::Ok {
            content_type: "image/jpeg",
            last_modified: None,
            body: encrypt_with_keystream(&ks, &make_solid_jpeg(50, 100, 150)),
        },
    );

    // "0302" 2024 -> corrupt truncated JPEG (missing EOI); 2021 -> valid JPEG
    let corrupt_jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xAA, 0xBB];
    routes.insert(
        format!("/flatfile?db=tm&f1-0302-i.21-{}", d_new.to_hex()),
        MockResponse::Ok {
            content_type: "image/jpeg",
            last_modified: None,
            body: encrypt_with_keystream(&ks, &corrupt_jpg),
        },
    );
    routes.insert(
        format!("/flatfile?db=tm&f1-0302-i.20-{}", d_old.to_hex()),
        MockResponse::Ok {
            content_type: "image/jpeg",
            last_modified: None,
            body: encrypt_with_keystream(&ks, &make_solid_jpeg(90, 180, 70)),
        },
    );

    let server = spawn_mock_keyhole_server(routes).await;
    let tmp = TempDir::new().unwrap();

    // Fast AIMD cooldown for test speed
    let mut cfg = EngineConfig {
        cache: CacheConfig {
            dir: tmp.path().to_path_buf(),
            mode: CacheMode::Full,
            ..CacheConfig::default()
        },
        egresses: vec![EgressConfig {
            name: "mock".into(),
            proxy_url: None,
            connections: 1,
            min_concurrency: 2,
            initial_concurrency: 4,
            max_concurrency: 8,
            max_rps: None,
        }],
        timeout_secs: 5,
        max_retries: 0,
        allow_custom_hosts: true,
        base_url_override: Some(server.base_url.clone()),
        disable_system_proxy: true,
        ..EngineConfig::default()
    };
    cfg.aimd_overrides = Some(gehi_core::AimdConfig {
        base_cooldown_ms: 20,
        max_cooldown_ms: 50,
        ..gehi_core::AimdConfig::default()
    });
    let engine = GehiEngine::new(cfg).unwrap();

    // Case A: "0301" gets 429 on 2024 -> MUST return RateLimited and NEVER request 2021!
    let t_0301 = KeyholeTile::from_path("0301").unwrap();
    let aoi_0301 = Aoi::from_bbox(inset_bbox(t_0301.bounds(), 0.1));
    let plans_0301 = engine
        .resolve_tiles(
            &aoi_0301,
            3,
            &ResolveOptions {
                target_date: Some(d_new),
                match_policy: DateMatchPolicy::OnOrBefore,
                ..ResolveOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(plans_0301[0].candidates.len(), 2);

    let err = engine
        .fetch_tiles(&plans_0301, true)
        .await
        .expect_err("429 must propagate as RateLimited");
    assert_eq!(err.code, ErrorCode::RateLimited);
    assert_eq!(
        server.stats.tile_hit_count(&url_0301_old),
        0,
        "CRITICAL ANTI-THROTTLE RULE: must NEVER cascade to older date after RateLimited"
    );

    // Wait briefly for the 20ms test cooldown to clear before Case B.
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;

    // Case B: "0302" gets corrupt JPEG on 2024 -> must reject (NOT cache) and fall back to 2021!
    let t_0302 = KeyholeTile::from_path("0302").unwrap();
    let aoi_0302 = Aoi::from_bbox(inset_bbox(t_0302.bounds(), 0.1));
    let plans_0302 = engine
        .resolve_tiles(
            &aoi_0302,
            3,
            &ResolveOptions {
                target_date: Some(d_new),
                match_policy: DateMatchPolicy::OnOrBefore,
                ..ResolveOptions::default()
            },
        )
        .await
        .unwrap();
    let fetched_0302 = engine.fetch_tiles(&plans_0302, true).await.unwrap();
    assert_eq!(fetched_0302.len(), 1);
    assert_eq!(
        fetched_0302[0].actual_record.as_ref().unwrap().packed_date,
        d_old,
        "corrupt JPEG on primary date must fall back to valid secondary date"
    );
    assert!(fetched_0302[0].rgb.is_some());
    assert!(engine.metrics().tile_invalid_jpeg >= 1);

    // Verify cancellation returns ErrorCode::Cancelled cleanly
    let cancel = Arc::new(AtomicBool::new(true));
    let cancel_tif = tmp.path().join("cancelled.tif");
    let cancel_err = engine
        .download_geotiff(
            &aoi_0302,
            3,
            &cancel_tif,
            &DownloadOptions::for_date(d_old),
            Some(cancel),
            None,
        )
        .await
        .expect_err("cancelled download must return Cancelled");
    assert_eq!(cancel_err.code, ErrorCode::Cancelled);
    assert!(!cancel_tif.exists());
}

// ===========================================================================
// Test 7: Multi-Stripe Pipelined Lookahead Concurrency & Zero Boundary Dupes
// ===========================================================================

#[tokio::test]
async fn e2e_pipelined_multistripe_lookahead_concurrency_and_zero_dupes() {
    let key: Vec<u8> = (0u8..24)
        .map(|i| i.wrapping_mul(19).wrapping_add(3))
        .collect();
    let ks = Keystream::from_key(&key).unwrap();
    let d_2024 = PackedDate::parse_iso("2024-06-15").unwrap();

    // Build a 4-wide x 8-tall (32 tiles, 8 stripes) grid at zoom 5:
    // Every tile at level 5 has parent at level 3 inside root packet "0", and its wave-1 packet
    // is its level-3 prefix (4 chars). Pick 4 columns x 8 rows spanning two vertically stacked
    // L3 parents ("0301" on south and "0302" on north -> wait: let's compute exact L5 tiles
    // by (col, row) so all 32 tiles form a contiguous 4x8 rectangle!).
    let cols = 16u32..20u32; // 4 columns wide
    let rows = 16u32..24u32; // 8 rows tall -> 8 TIFF stripes!

    let mut tiles_l5 = Vec::new();
    for r in rows.clone() {
        for c in cols.clone() {
            tiles_l5.push(KeyholeTile::from_row_col(r, c, 5).unwrap());
        }
    }
    assert_eq!(tiles_l5.len(), 32);

    // Group L5 tiles by their level-3 packet prefix (length 4).
    let mut wave1_groups: std::collections::BTreeMap<String, Vec<KeyholeTile>> =
        std::collections::BTreeMap::new();
    for t in &tiles_l5 {
        wave1_groups
            .entry(t.path[..4].to_owned())
            .or_default()
            .push(t.clone());
    }

    let mut root_nodes = Vec::new();
    let mut routes: HashMap<String, MockResponse> = HashMap::new();
    let solid_jpg = encrypt_with_keystream(&ks, &make_solid_jpeg(75, 145, 215));

    for (idx, (prefix, group_tiles)) in wave1_groups.iter().enumerate() {
        let pkt_epoch = 200 + idx as u32;
        root_nodes.push(MockNodeSpec {
            path: prefix.clone(),
            cache_node_epoch: pkt_epoch,
            default_imagery_epoch: 0,
            dated: vec![],
        });

        let mut child_nodes = Vec::new();
        for (j, t) in group_tiles.iter().enumerate() {
            let tile_epoch = 1000 + (idx as u32) * 100 + j as u32;
            child_nodes.push(MockNodeSpec {
                path: t.path.clone(),
                cache_node_epoch: 0,
                default_imagery_epoch: 0,
                dated: vec![MockDatedEntry {
                    date: d_2024,
                    epoch: tile_epoch,
                    provider: 1,
                }],
            });
            routes.insert(
                format!(
                    "/flatfile?db=tm&f1-{}-i.{tile_epoch}-{}",
                    t.path,
                    d_2024.to_hex()
                ),
                MockResponse::Ok {
                    content_type: "image/jpeg",
                    last_modified: None,
                    body: solid_jpg.clone(),
                },
            );
        }

        let pkt_bytes = build_mock_packet(&ks, pkt_epoch, &child_nodes);
        routes.insert(
            format!("/flatfile?db=tm&qp-{prefix}-q.{pkt_epoch}"),
            MockResponse::Ok {
                content_type: "application/octet-stream",
                last_modified: None,
                body: pkt_bytes,
            },
        );
    }

    let dbroot_bytes = build_mock_dbroot(&key, 100, &[(1, "LookaheadTestProvider")]);
    let pkt_root = build_mock_packet(&ks, 100, &root_nodes);
    routes.insert(
        "/dbRoot.v5?db=tm&hl=en&gl=us&output=proto".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: dbroot_bytes,
        },
    );
    routes.insert(
        "/flatfile?db=tm&qp-0-q.100".into(),
        MockResponse::Ok {
            content_type: "application/octet-stream",
            last_modified: None,
            body: pkt_root,
        },
    );

    // Spawn a delayed mock server that tracks peak concurrent in-flight tile HTTP requests.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let routes_arc = Arc::new(routes);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight_seen = Arc::new(AtomicUsize::new(0));
    let total_tile_reqs = Arc::new(AtomicUsize::new(0));

    let in_flight_s = Arc::clone(&in_flight);
    let max_seen_s = Arc::clone(&max_in_flight_seen);
    let total_reqs_s = Arc::clone(&total_tile_reqs);
    let server_handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let routes = Arc::clone(&routes_arc);
            let in_flight = Arc::clone(&in_flight_s);
            let max_seen = Arc::clone(&max_seen_s);
            let total_reqs = Arc::clone(&total_reqs_s);
            tokio::spawn(async move {
                let mut req_buf = Vec::with_capacity(1024);
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if req_buf.windows(4).any(|w| w == b"\r\n\r\n") || req_buf.len() > 16_384 {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&req_buf);
                let target = req_str
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/");

                let is_tile = target.contains("f1-");
                if is_tile {
                    total_reqs.fetch_add(1, Ordering::SeqCst);
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(cur, Ordering::SeqCst);
                    // Hold response briefly so concurrent multi-stripe requests visibly overlap.
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                }

                let resp = routes
                    .get(target)
                    .cloned()
                    .unwrap_or(MockResponse::Status(404, "Not Found"));

                match resp {
                    MockResponse::Ok {
                        content_type, body, ..
                    } => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                    }
                    MockResponse::Status(code, reason) => {
                        let raw = format!(
                            "HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(raw.as_bytes()).await;
                    }
                }
                let _ = stream.shutdown().await;
                if is_tile {
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
    });

    // Compute exact inset BBox covering strictly our 4x8 tile grid.
    let sw = KeyholeTile::from_row_col(16, 16, 5).unwrap().bounds();
    let ne = KeyholeTile::from_row_col(23, 19, 5).unwrap().bounds();
    let full = BBox::new(sw.west, sw.south, ne.east, ne.north).unwrap();
    let aoi = Aoi::from_bbox(inset_bbox(full, 0.01));

    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&format!("http://{addr}"), tmp.path(), CacheMode::MetaOnly);
    let out_tif = tmp.path().join("pipelined_4x8.tif");

    let report = engine
        .download_geotiff(
            &aoi,
            5,
            &out_tif,
            &DownloadOptions {
                target_date: Some(d_2024),
                match_policy: DateMatchPolicy::Exact,
                compression: Compression::Deflate,
                ..DownloadOptions::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

    server_handle.abort();

    assert!(out_tif.is_file());
    assert_eq!(report.total_tiles, 32);
    assert_eq!(report.resolved_tiles, 32);
    assert_eq!(report.missing_tiles, 0);
    assert_eq!(
        total_tile_reqs.load(Ordering::SeqCst),
        32,
        "each tile across all 8 stripes must be fetched strictly once (0 boundary dupes)"
    );
    let peak_concurrent = max_in_flight_seen.load(Ordering::SeqCst);
    assert!(
        peak_concurrent > 4,
        "pipelined lookahead must overlap multiple stripes simultaneously (stripe width=4, observed peak concurrent={peak_concurrent})"
    );
}

// ===========================================================================
// Test 8: P0 gdalwarp Security Validation (CRS & Leading-Dash Path Rejection)
// ===========================================================================

#[test]
fn e2e_reproject_gdalwarp_rejects_unsafe_crs_and_dash_paths() {
    let tmp = TempDir::new().unwrap();
    let valid_src = tmp.path().join("valid.tif");
    std::fs::write(&valid_src, b"dummy").unwrap();
    let valid_dst = tmp.path().join("out.tif");

    for bad_crs in [
        "",
        "   ",
        "-co",
        "--help",
        "EPSG:3857 -co COMPRESS=NONE",
        "EPSG:abc",
        "EPSG:3857;rm",
        "PROJ4:+proj=merc",
    ] {
        let err = gehi_core::raster::reproject_with_gdalwarp(&valid_src, &valid_dst, bad_crs, None)
            .expect_err(&format!("must reject unsafe target_crs '{bad_crs}'"));
        assert_eq!(err.code, ErrorCode::InvalidInput, "crs='{bad_crs}'");
    }

    let dash_src = tmp.path().join("-evil_src.tif");
    std::fs::write(&dash_src, b"dummy").unwrap();
    let err_src =
        gehi_core::raster::reproject_with_gdalwarp(&dash_src, &valid_dst, "EPSG:3857", None)
            .expect_err("must reject leading '-' src filename");
    assert_eq!(err_src.code, ErrorCode::InvalidInput);

    let dash_dst = tmp.path().join("-evil_dst.tif");
    let err_dst =
        gehi_core::raster::reproject_with_gdalwarp(&valid_src, &dash_dst, "EPSG:3857", None)
            .expect_err("must reject leading '-' dst filename");
    assert_eq!(err_dst.code, ErrorCode::InvalidInput);
}

// ===========================================================================
// Test 9: P2 Raw-JPEG Pass-Through GeoTIFF (zero decode & zero re-encode)
// ===========================================================================

#[tokio::test]
async fn e2e_download_geotiff_jpeg_passthrough_zero_reencode() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&world.server.base_url, tmp.path(), CacheMode::MetaOnly);

    // Inset bbox inside native L5 tile "030133" -> snapped grid is exact 256x256!
    let tile = KeyholeTile::from_path("030133").unwrap();
    let aoi = Aoi::from_bbox(inset_bbox(tile.bounds(), 0.1));
    let out_tif = tmp.path().join("passthrough_l5.tif");

    let opts = DownloadOptions {
        target_date: Some(world.d_2024),
        match_policy: DateMatchPolicy::Exact,
        compression: Compression::Jpeg { quality: 92 },
        jpeg_passthrough: true,
        ..DownloadOptions::default()
    };

    let plan = engine.plan_download(&aoi, 5, &opts).await.unwrap();
    assert_eq!(
        plan.raster_width, 256,
        "tile-snapped L5 grid must be 256px wide"
    );
    assert_eq!(
        plan.raster_height, 256,
        "tile-snapped L5 grid must be 256px tall"
    );

    let report = engine
        .download_geotiff(&aoi, 5, &out_tif, &opts, None, None)
        .await
        .unwrap();

    assert!(out_tif.is_file());
    assert_eq!(report.width, 256);
    assert_eq!(report.height, 256);
    assert_eq!(report.bands, 3);
    assert_eq!(report.total_tiles, 1);
    assert_eq!(report.resolved_tiles, 1);
    assert_eq!(report.missing_tiles, 0);
    assert_eq!(report.crs, "EPSG:4326");

    let raw = std::fs::read(&out_tif).unwrap();
    assert!(raw.len() > 256, "non-trivial GeoTIFF output");
    assert_eq!(&raw[0..2], b"II", "little-endian TIFF header");

    if let Some(gdalinfo) = find_gdalinfo() {
        let info = run_gdalinfo_json(&gdalinfo, &out_tif);
        assert_eq!(info["size"], serde_json::json!([256, 256]));
        assert_eq!(
            info["metadata"]["IMAGE_STRUCTURE"]["COMPRESSION"],
            serde_json::json!("YCbCr JPEG")
        );
        assert_eq!(info["bands"].as_array().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn e2e_default_jpeg_passthrough_and_automatic_deflate_fallback() {
    let world = build_standard_world().await;
    let tmp = TempDir::new().unwrap();
    let engine = make_engine(&world.server.base_url, tmp.path(), CacheMode::MetaOnly);

    // 1. Default DownloadOptions must enable jpeg_passthrough with Deflate fallback.
    let default_opts = DownloadOptions::default();
    assert!(default_opts.jpeg_passthrough);
    assert_eq!(default_opts.compression, Compression::Deflate);

    let tile = KeyholeTile::from_path("030133").unwrap();
    let aoi = Aoi::from_bbox(inset_bbox(tile.bounds(), 0.1));

    // 2. Plain default download uses raw JPEG pass-through (snapped 256x256, 3-band YCbCr JPEG).
    let out_default = tmp.path().join("default_passthrough.tif");
    let opts_default = DownloadOptions {
        target_date: Some(world.d_2024),
        match_policy: DateMatchPolicy::Exact,
        ..DownloadOptions::default()
    };
    let rep_default = engine
        .download_geotiff(&aoi, 5, &out_default, &opts_default, None, None)
        .await
        .unwrap();
    assert_eq!(rep_default.width, 256);
    assert_eq!(rep_default.height, 256);
    assert_eq!(rep_default.bands, 3);
    if let Some(gdalinfo) = find_gdalinfo() {
        let info = run_gdalinfo_json(&gdalinfo, &out_default);
        assert_eq!(
            info["metadata"]["IMAGE_STRUCTURE"]["COMPRESSION"],
            serde_json::json!("YCbCr JPEG")
        );
        assert_eq!(info["bands"].as_array().unwrap().len(), 3);
    }

    // 3. Default + alpha=true automatically falls back to Deflate (4-band RGBA) with zero error.
    let out_alpha = tmp.path().join("default_alpha_fallback.tif");
    let opts_alpha = DownloadOptions {
        target_date: Some(world.d_2024),
        match_policy: DateMatchPolicy::Exact,
        alpha: true,
        ..DownloadOptions::default()
    };
    let rep_alpha = engine
        .download_geotiff(&aoi, 5, &out_alpha, &opts_alpha, None, None)
        .await
        .unwrap();
    assert_eq!(rep_alpha.bands, 4);
    assert!(rep_alpha.width < 256 && rep_alpha.height < 256);
    if let Some(gdalinfo) = find_gdalinfo() {
        let info = run_gdalinfo_json(&gdalinfo, &out_alpha);
        assert_eq!(
            info["metadata"]["IMAGE_STRUCTURE"]["COMPRESSION"],
            serde_json::json!("DEFLATE")
        );
        assert_eq!(info["bands"].as_array().unwrap().len(), 4);
    }

    // 4. Default + preview_png automatically falls back to Deflate and writes the preview PNG.
    let out_prev_tif = tmp.path().join("default_preview_fallback.tif");
    let out_prev_png = tmp.path().join("default_preview.png");
    let opts_prev = DownloadOptions {
        target_date: Some(world.d_2024),
        match_policy: DateMatchPolicy::Exact,
        preview_png: Some(out_prev_png.clone()),
        ..DownloadOptions::default()
    };
    let rep_prev = engine
        .download_geotiff(&aoi, 5, &out_prev_tif, &opts_prev, None, None)
        .await
        .unwrap();
    assert_eq!(rep_prev.bands, 3);
    assert!(out_prev_png.is_file());
    if let Some(gdalinfo) = find_gdalinfo() {
        let info = run_gdalinfo_json(&gdalinfo, &out_prev_tif);
        assert_eq!(
            info["metadata"]["IMAGE_STRUCTURE"]["COMPRESSION"],
            serde_json::json!("DEFLATE")
        );
    }
}
