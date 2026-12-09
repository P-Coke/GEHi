use flate2::Compression;
use flate2::write::ZlibEncoder;
use gehi_core::error::ErrorCode;
use gehi_core::proto::{
    Keystream, decrypt_reference_in_place, packet_url, parse_encrypted_dbroot,
    parse_quadtree_packet, unpack_zlib, wire,
};
use gehi_core::tile::{Aoi, BBox, KeyholeTile, MAX_LEVEL, MIN_JPEG_DATE, PackedDate};
use std::collections::HashMap;
use std::io::Write;

const ROOT_INDEX_JSON: &str = include_str!("fixtures/RootIndexDictionary.json");
const SUB_INDEX_JSON: &str = include_str!("fixtures/SubIndexDictionary.json");

// --- Minimal proto2 encoder helpers for synthetic golden tests ---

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

fn pack_zlib(data: &[u8], big_endian: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if big_endian {
        out.extend_from_slice(&0xadde_6874u32.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    } else {
        out.extend_from_slice(&0x7468_deadu32.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    out.extend_from_slice(&enc.finish().unwrap());
    out
}

// =========================================================================
// 1. Golden Subindex Dictionaries (All 85 Root + All 340 Sub across 4..=24)
// =========================================================================

#[test]
fn golden_all_85_root_indices() {
    let dict: HashMap<String, u32> = serde_json::from_str(ROOT_INDEX_JSON).unwrap();
    assert_eq!(dict.len(), 85);

    for (path, &expected) in &dict {
        let tile = KeyholeTile::from_path(path).unwrap();
        assert_eq!(tile.path, *path);
        assert_eq!(tile.subindex, expected, "root path={path}");
        assert_eq!(KeyholeTile::subindex(path).unwrap(), expected);
        // Round-trip row/col -> path
        let rt = KeyholeTile::from_row_col(tile.row, tile.col, tile.level).unwrap();
        assert_eq!(rt, tile);
    }

    let root = KeyholeTile::from_path("0").unwrap();
    assert!(root.is_root());
    assert_eq!(root.level, 0);
    assert_eq!(root.subindex, 0);
    assert!(root.parent().is_none());
}

#[test]
fn golden_all_340_subindices_lengths_4_to_24() {
    let dict: HashMap<String, u32> = serde_json::from_str(SUB_INDEX_JSON).unwrap();
    assert_eq!(dict.len(), 340);

    let prefixes = [
        "0000",
        "00000000",
        "000000000000",
        "0000000000000000",
        "00000000000000000000",
        "000000000000000000000000",
    ];
    let mut checked = 0usize;
    for prefix in prefixes {
        for (suffix, &expected) in &dict {
            let full_path = format!("{prefix}{suffix}");
            let tile = KeyholeTile::from_path(&full_path).unwrap();
            assert_eq!(tile.subindex, expected, "full_path={full_path}");
            assert_eq!(tile.path, full_path);
            checked += 1;
        }
    }
    assert_eq!(checked, 6 * 340);
}

// =========================================================================
// 2. KeyholeTile & Coordinate Edge Cases
// =========================================================================

#[test]
fn golden_keyhole_tile_vectors_and_max_level() {
    let max_rc = (1u32 << MAX_LEVEL) - 1;
    let cases = [
        (0u32, 0u32, 0u8, "0"),
        (0, 0, 1, "00"),
        (0, 1, 1, "01"),
        (1, 1, 1, "02"),
        (1, 0, 1, "03"),
        ((1 << 10) - 1, 0, 10, "03333333333"),
        (0, (1 << 10) - 1, 10, "01111111111"),
        ((1 << 10) - 1, (1 << 10) - 1, 10, "02222222222"),
        (max_rc, 0, MAX_LEVEL, "0333333333333333333333333333333"),
        (0, max_rc, MAX_LEVEL, "0111111111111111111111111111111"),
        (max_rc, max_rc, MAX_LEVEL, "0222222222222222222222222222222"),
        (0b0111011011, 0b1101101101, 10, "01232132132"),
        (19823, 5242, 15, "0301320302212323"),
    ];

    for (row, col, level, expected_path) in cases {
        let by_rc = KeyholeTile::from_row_col(row, col, level).unwrap();
        assert_eq!(by_rc.path, expected_path);
        assert_eq!(by_rc.level, level);
        let by_path = KeyholeTile::from_path(expected_path).unwrap();
        assert_eq!(by_path, by_rc);
    }

    assert_eq!(KeyholeTile::subindex("0301").unwrap(), 70);
    assert_eq!(KeyholeTile::subindex("0301320302212323").unwrap(), 251);

    // Invalid paths from QtPathTest.cs
    for bad in [
        "1", "01234", "012334", "0000134", "00001304", "10001304", " 02322", "",
    ] {
        let err = KeyholeTile::from_path(bad).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput, "bad path={bad:?}");
    }

    // Out-of-range row/col/level from KeyholeTileTests.cs
    assert!(KeyholeTile::from_row_col(1 << 10, 0, 10).is_err());
    assert!(KeyholeTile::from_row_col(0, 1 << 10, 10).is_err());
    assert!(KeyholeTile::from_row_col(0, 0, 31).is_err());
}

#[test]
fn golden_packet_prefixes_and_parent_chain() {
    // Mirrors QtPathTest.EnumerateIndices across levels 0..=30
    let full = "0301320302212323012301230123012";
    assert_eq!(full.len(), 31);
    for level in 0..=MAX_LEVEL {
        let qtp = &full[..=level as usize];
        let tile = KeyholeTile::from_path(qtp).unwrap();
        let prefixes = tile.packet_prefixes();
        let mut idx = 0usize;
        for p in &prefixes {
            idx += 4;
            assert_eq!(p.path, &qtp[..idx]);
        }
        let diff = qtp.len() - idx;
        let expected_diff = ((qtp.len() - 1) % 4) + 1;
        assert_eq!(diff, expected_diff, "level={level}");
    }

    // Parent chain walk
    let mut cur = KeyholeTile::from_path("0301320302212323").unwrap();
    while let Some(parent) = cur.parent() {
        assert_eq!(parent.level, cur.level - 1);
        assert_eq!(parent.row, cur.row / 2);
        assert_eq!(parent.col, cur.col / 2);
        assert_eq!(parent.path, cur.path[..cur.path.len() - 1]);
        cur = parent;
    }
    assert!(cur.is_root());
}

#[test]
fn golden_coordinate_edge_cases_and_lat_lon_swap_hint() {
    // Note: CoordinateTests.cs passes (lat, lon); our API takes (lon, lat).
    let cases = [
        (0.0, 0.0, 0u8, 0u32, 0u32),
        (0.0, 0.0, 1, 1, 1),
        (180.0, 0.0, 1, 1, 1),
        (0.0, 1e-8, 1, 1, 1),
        (0.0, -1e-8, 1, 0, 1),
        (0.0, 90.0, 1, 1, 1),
        (1e-8, 0.0, 1, 1, 1),
        (-1e-8, 0.0, 1, 1, 0),
    ];
    for (lon, lat, z, expected_row, expected_col) in cases {
        let (row, col) = KeyholeTile::lon_lat_to_row_col(lon, lat, z).unwrap();
        assert_eq!(
            (row, col),
            (expected_row, expected_col),
            "lon={lon}, lat={lat}, z={z}"
        );
    }

    // Passing Beijing (lat=39.9, lon=116.4) swapped as (39.9, 116.4) must give explicit swap hint!
    let err = KeyholeTile::lon_lat_to_row_col(39.9, 116.4, 15).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(
        err.hint.to_ascii_lowercase().contains("swap"),
        "expected lat/lon swap hint, got: {}",
        err.hint
    );
}

#[test]
fn packed_date_and_aoi_tests() {
    let d = PackedDate::parse_iso("2024-06-15").unwrap();
    assert_eq!(d.year(), 2024);
    assert_eq!(d.month(), 6);
    assert_eq!(d.day(), 15);
    assert_eq!(d.to_iso(), "2024-06-15");
    assert_eq!(d.0, (2024 << 9) | (6 << 5) | 15);
    assert_eq!(d.to_hex(), format!("{:x}", d.0));
    assert_eq!(PackedDate::from_packed(d.0).unwrap(), d);

    assert!(PackedDate::from_packed(MIN_JPEG_DATE).is_err());
    assert!(PackedDate::from_packed(0).is_err());
    assert!(PackedDate::from_ymd(2024, 2, 30).is_err());
    assert!(PackedDate::parse_iso("2024/06/15").is_err());

    // BBox & antimeridian
    let bbox = BBox::parse_str("116.3, 39.8, 116.5, 40.0").unwrap();
    assert!(!bbox.is_antimeridian_crossing());
    assert!(bbox.area_km2() > 300.0 && bbox.area_km2() < 500.0);
    assert!(bbox.contains_point(116.4, 39.9));

    let anti = BBox::new(179.0, -10.0, -179.0, 10.0).unwrap();
    assert!(anti.is_antimeridian_crossing());
    assert!(anti.contains_point(179.5, 0.0));
    assert!(anti.contains_point(-179.5, 0.0));
    assert!(!anti.contains_point(0.0, 0.0));
    let anti_tiles = Aoi::from_bbox(anti).tiles_for_zoom(6).unwrap();
    assert!(anti_tiles.len() >= 2);

    // GeoJSON & WKT AOI
    let wkt_aoi =
        Aoi::from_wkt_str("POLYGON((116.3 39.8, 116.5 39.8, 116.5 40.0, 116.3 40.0, 116.3 39.8))")
            .unwrap();
    assert!(wkt_aoi.contains_point(116.4, 39.9));
    assert!(!wkt_aoi.contains_point(117.0, 39.9));
    let tiles = wkt_aoi.tiles_for_zoom(12).unwrap();
    assert!(!tiles.is_empty());
    assert!(tiles.iter().all(|t| wkt_aoi.intersects_tile(t)));

    let gj = r#"{
        "type": "Feature",
        "properties": {},
        "geometry": {
            "type": "Polygon",
            "coordinates": [[[116.3, 39.8], [116.5, 39.8], [116.5, 40.0], [116.3, 40.0], [116.3, 39.8]]]
        }
    }"#;
    let gj_aoi = Aoi::from_geojson_str(gj).unwrap();
    assert_eq!(gj_aoi.tiles_for_zoom(12).unwrap(), tiles);

    // File loading
    let tmp = tempfile::Builder::new()
        .suffix(".geojson")
        .tempfile()
        .unwrap();
    std::fs::write(tmp.path(), gj).unwrap();
    let file_aoi = Aoi::from_file(tmp.path()).unwrap();
    assert_eq!(file_aoi.tiles_for_zoom(12).unwrap(), tiles);
}

// =========================================================================
// 3. Proto2 Wire Reader & Malformed Vectors
// =========================================================================

#[test]
fn wire_group_framing_and_malformed_vectors() {
    // Exact valid vector from ref/geo-downloader/.../keyhole/wire.rs:109
    let fields = wire::parse(&[0x13, 0x18, 7, 0x22, 2, 0x08, 3, 0x14]).unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].number, 2);
    let wire::Value::Group(ref g) = fields[0].value else {
        panic!("expected proto2 group");
    };
    assert_eq!(wire::int(g, 3), Some(7));
    assert_eq!(wire::bytes(g, 4), Some(&[8u8, 3u8][..]));

    // Exact 4 malformed vectors from wire.rs:115-120 + additional edge cases
    let bad_vectors: &[&[u8]] = &[
        &[0x13, 0x1c],             // mismatched end group (start 2, end 3)
        &[0x13, 0x18, 7],          // unterminated group
        &[0x14],                   // unexpected end group at top level
        &[0x0a, 10, 1],            // truncated length-delimited field
        &[0x00, 0x01],             // field number 0
        &[0x0e],                   // wire type 6 (invalid)
        &[0x0f],                   // wire type 7 (invalid)
        &[0x08, 0x80, 0x80, 0x80], // truncated varint
        &[0x0d, 1, 2],             // truncated fixed32
        &[0x09, 1, 2, 3, 4],       // truncated fixed64
    ];
    for bad in bad_vectors {
        let err = wire::parse(bad).unwrap_err();
        assert_eq!(err.code, ErrorCode::Protocol, "vector={bad:02x?}");
    }

    // Excessive group nesting (> 16)
    let mut deep = vec![0x13u8; 20]; // start group field 2
    deep.extend(std::iter::repeat_n(0x14u8, 20)); // end group field 2
    assert_eq!(wire::parse(&deep).unwrap_err().code, ErrorCode::Protocol);
}

// =========================================================================
// 4. Keystream 64-bit Fast XOR vs Reference Byte-Loop Bit-Exact Equivalence
// =========================================================================

#[test]
fn keystream_matches_reference_byte_loop_bit_for_bit() {
    let key_lens = [24usize, 32, 40, 48, 72, 1016, 1024, 2048];
    let buf_lens = [
        0usize, 1, 7, 8, 9, 15, 23, 24, 25, 1015, 1016, 1017, 4099, 65537,
    ];

    for key_len in key_lens {
        let key: Vec<u8> = (0..key_len)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 3) ^ 0x5a) & 0xff) as u8)
            .collect();
        let ks = Keystream::from_key(&key).unwrap();
        assert_eq!(ks.period_len(), key_len);

        for buf_len in buf_lens {
            let orig: Vec<u8> = (0..buf_len)
                .map(|i| ((i.wrapping_mul(37).wrapping_add(17)) & 0xff) as u8)
                .collect();
            let mut fast = orig.clone();
            let mut reference = orig.clone();

            ks.decrypt_in_place(&mut fast);
            decrypt_reference_in_place(&key, &mut reference).unwrap();
            assert_eq!(
                fast, reference,
                "mismatch for key_len={key_len}, buf_len={buf_len}"
            );

            // Involution property: decrypting twice restores original
            ks.decrypt_in_place(&mut fast);
            assert_eq!(fast, orig);
        }
    }

    // Invalid key lengths
    for bad_len in [0usize, 8, 16, 23, 25, 1000 + 4, 65536 + 8] {
        let bad_key = vec![0xaa; bad_len];
        assert_eq!(
            Keystream::from_key(&bad_key).unwrap_err().code,
            ErrorCode::Protocol
        );
    }
}

#[test]
fn zlib_unpack_le_be_and_errors() {
    let payload = b"Keyhole quadtree packet test payload 1234567890!";

    let le = pack_zlib(payload, false);
    assert_eq!(unpack_zlib(&le).unwrap(), payload);

    let be = pack_zlib(payload, true);
    assert_eq!(unpack_zlib(&be).unwrap(), payload);

    // Wrong magic
    let mut bad_magic = le.clone();
    bad_magic[0] ^= 0xff;
    assert_eq!(
        unpack_zlib(&bad_magic).unwrap_err().code,
        ErrorCode::Protocol
    );

    // Declared length mismatch
    let mut wrong_len = le.clone();
    let bogus = (payload.len() as u32) + 5;
    wrong_len[4..8].copy_from_slice(&bogus.to_le_bytes());
    assert_eq!(
        unpack_zlib(&wrong_len).unwrap_err().code,
        ErrorCode::Protocol
    );

    // Declared size > 32 MiB budget exceeded
    let mut bomb = le.clone();
    bomb[4..8].copy_from_slice(&(64u32 * 1024 * 1024).to_le_bytes());
    assert_eq!(
        unpack_zlib(&bomb).unwrap_err().code,
        ErrorCode::BudgetExceeded
    );
}

// =========================================================================
// 5. DbRoot & QuadtreePacket (including provider == 0 fallback!)
// =========================================================================

#[test]
fn synthetic_encrypted_dbroot_roundtrip() {
    // Build DbRootProto
    let mut dbroot_proto = Vec::new();

    // #8 StringEntryProto: id=42 -> "Maxar Technologies"
    let mut str_entry = Vec::new();
    push_varint_field(1, 42, &mut str_entry);
    push_bytes_field(2, b"Maxar Technologies", &mut str_entry);
    push_bytes_field(8, &str_entry, &mut dbroot_proto);

    // #3 ProviderInfoProto: id=10 -> inline "Airbus"
    let mut copy_inline = Vec::new();
    push_bytes_field(2, b"Airbus", &mut copy_inline);
    let mut prov1 = Vec::new();
    push_varint_field(1, 10, &mut prov1);
    push_bytes_field(2, &copy_inline, &mut prov1);
    push_bytes_field(3, &prov1, &mut dbroot_proto);

    // #3 ProviderInfoProto: id=20 -> string_id=42 ("Maxar Technologies")
    let mut copy_ref = Vec::new();
    push_varint_field(1, 42, &mut copy_ref);
    let mut prov2 = Vec::new();
    push_varint_field(1, 20, &mut prov2);
    push_bytes_field(2, &copy_ref, &mut prov2);
    push_bytes_field(3, &prov2, &mut dbroot_proto);

    // #13 DatabaseVersionProto: #1 quadtree_version = 987
    let mut ver = Vec::new();
    push_varint_field(1, 987, &mut ver);
    push_bytes_field(13, &ver, &mut dbroot_proto);

    // Pack zlib + encrypt with 1016-byte key
    let key: Vec<u8> = (0..1016).map(|i| ((i * 73 + 19) & 0xff) as u8).collect();
    let ks = Keystream::from_key(&key).unwrap();
    let mut packed = pack_zlib(&dbroot_proto, false);
    ks.decrypt_in_place(&mut packed);

    let mut enc_proto = Vec::new();
    push_bytes_field(2, &key, &mut enc_proto);
    push_bytes_field(3, &packed, &mut enc_proto);

    let parsed = parse_encrypted_dbroot(&enc_proto).unwrap();
    assert_eq!(parsed.quadtree_version, 987);
    assert_eq!(parsed.root_id.len(), 64);
    assert_eq!(parsed.key, key);
    assert_eq!(
        parsed.providers.get(&10).map(String::as_str),
        Some("Airbus")
    );
    assert_eq!(
        parsed.providers.get(&20).map(String::as_str),
        Some("Maxar Technologies")
    );
}

#[test]
fn synthetic_quadtree_packet_provider_zero_fallback_and_filters() {
    let d_hist = PackedDate::from_ymd(2020, 5, 14).unwrap();
    let d_default = PackedDate::from_ymd(2024, 9, 1).unwrap();
    let d_timed = PackedDate::from_ymd(2021, 3, 10).unwrap();

    // Build QuadtreeImageryDates (#1 repeated QuadtreeImageryDatedTile)
    let mut dates_layer = Vec::new();

    // 1. Valid historical tile (provider = 15, epoch = 301)
    let mut dt1 = Vec::new();
    push_varint_field(1, d_hist.0 as u64, &mut dt1);
    push_varint_field(2, 301, &mut dt1);
    push_varint_field(3, 15, &mut dt1);
    push_bytes_field(1, &dt1, &mut dates_layer);

    // 2. Duplicate of d_hist (should deduplicate cleanly)
    push_bytes_field(1, &dt1, &mut dates_layer);

    // 3. CRITICAL: provider == 0 tile (should use default_imagery_epoch=777 -> kh.google.com!)
    let mut dt_default = Vec::new();
    push_varint_field(1, d_default.0 as u64, &mut dt_default);
    push_varint_field(2, 0, &mut dt_default);
    push_varint_field(3, 0, &mut dt_default);
    push_bytes_field(1, &dt_default, &mut dates_layer);

    // 4. Sentinel date == MIN_JPEG_DATE (545) -> MUST BE SKIPPED
    let mut dt_sentinel = Vec::new();
    push_varint_field(1, MIN_JPEG_DATE as u64, &mut dt_sentinel);
    push_varint_field(2, 99, &mut dt_sentinel);
    push_varint_field(3, 12, &mut dt_sentinel);
    push_bytes_field(1, &dt_sentinel, &mut dates_layer);

    // 5. timed_tiles (#4 present) -> MUST BE SKIPPED
    let mut dt_timed = Vec::new();
    push_varint_field(1, d_timed.0 as u64, &mut dt_timed);
    push_varint_field(2, 400, &mut dt_timed);
    push_varint_field(3, 15, &mut dt_timed);
    push_bytes_field(4, b"timed", &mut dt_timed);
    push_bytes_field(1, &dt_timed, &mut dates_layer);

    // 6. Invalid calendar date (2023-02-30) -> MUST BE SKIPPED
    let mut dt_bad_cal = Vec::new();
    let bad_packed = (2023u64 << 9) | (2 << 5) | 30;
    push_varint_field(1, bad_packed, &mut dt_bad_cal);
    push_varint_field(2, 401, &mut dt_bad_cal);
    push_varint_field(3, 15, &mut dt_bad_cal);
    push_bytes_field(1, &dt_bad_cal, &mut dates_layer);

    // Build QuadtreeNode:
    // - #2 cache_node_epoch = 555
    // - #3 Layer(type=0 IMAGERY, layer_epoch=777)
    // - #3 Layer(type=3 IMAGERY_HISTORY, dates_layer)
    let mut layer_default = Vec::new();
    push_varint_field(1, 0, &mut layer_default); // IMAGERY
    push_varint_field(2, 777, &mut layer_default);

    let mut layer_history = Vec::new();
    push_varint_field(1, 3, &mut layer_history); // IMAGERY_HISTORY
    push_bytes_field(4, &dates_layer, &mut layer_history);

    let mut node_bytes = Vec::new();
    push_varint_field(2, 555, &mut node_bytes);
    push_bytes_field(3, &layer_default, &mut node_bytes);
    push_bytes_field(3, &layer_history, &mut node_bytes);

    // Build SparseQuadtreeNode group (#2): #3 index=251, #4 node_bytes
    let mut group_inner = Vec::new();
    push_varint_field(3, 251, &mut group_inner);
    push_bytes_field(4, &node_bytes, &mut group_inner);

    let mut packet_bytes = Vec::new();
    push_varint_field(1, 900, &mut packet_bytes);
    push_group_field(2, &group_inner, &mut packet_bytes);

    let pkt = parse_quadtree_packet(&packet_bytes).unwrap();
    assert_eq!(pkt.packet_epoch, 900);
    assert_eq!(pkt.nodes.len(), 1);

    let node = pkt.nodes.get(&251).unwrap();
    assert_eq!(node.cache_node_epoch, 555);
    assert_eq!(node.default_imagery_epoch, 777);
    assert_eq!(node.dated_tiles.len(), 2);

    // Sorted chronologically: 2020-05-14 (historical) then 2024-09-01 (default layer)
    let r0 = &node.dated_tiles[0];
    assert_eq!(r0.packed_date, d_hist);
    assert_eq!(r0.epoch, 301);
    assert_eq!(r0.provider, 15);
    assert!(!r0.is_default_layer);
    assert_eq!(
        r0.asset_url("0301320302212323"),
        format!(
            "https://khmdb.google.com/flatfile?db=tm&f1-0301320302212323-i.301-{}",
            d_hist.to_hex()
        )
    );

    let r1 = &node.dated_tiles[1];
    assert_eq!(r1.packed_date, d_default);
    assert_eq!(r1.epoch, 777);
    assert_eq!(r1.provider, 0);
    assert!(r1.is_default_layer);
    assert_eq!(
        r1.asset_url("0301320302212323"),
        "https://kh.google.com/flatfile?f1-0301320302212323-i.777"
    );

    assert_eq!(
        packet_url("0301", 555),
        "https://khmdb.google.com/flatfile?db=tm&qp-0301-q.555"
    );

    // Non-group field #2 must fail with Protocol error
    let mut bad_packet = Vec::new();
    push_bytes_field(2, b"not_a_group", &mut bad_packet);
    assert_eq!(
        parse_quadtree_packet(&bad_packet).unwrap_err().code,
        ErrorCode::Protocol
    );
}
