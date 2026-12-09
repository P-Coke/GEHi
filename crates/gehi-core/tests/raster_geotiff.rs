use gehi_core::error::ErrorCode;
use gehi_core::raster::{
    BigTiffMode, Compression, GeoTiffWriterOptions, JpegPassthroughOptions, RGB_TILE_BYTES,
    RasterGridSpec, ResampleMode, RgbTile, StreamingGeoTiffWriter, TILE_SIZE, TileBufferPool,
    crop_and_upscale_parent, discover_gdalwarp, encode_rgba_png, inspect_jpeg_header,
    render_xyz_rgba, reproject_with_gdalwarp, validate_and_decode_jpeg,
    validate_and_decode_jpeg_pooled, write_preview_png, xyz_tile_bounds,
};
use gehi_core::tile::{Aoi, BBox, KeyholeTile};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use tiff_core::{ByteOrder, Compression as TiffCompression, Predictor};
use tiff_writer::JpegOptions;
use tiff_writer::compress::{BlockEncodingOptions, compress_block};

fn make_synthetic_jpeg(
    pixels: &[u8],
    width: usize,
    samples_per_pixel: u16,
    quality: u8,
) -> Vec<u8> {
    let jpeg_opts = JpegOptions { quality };
    let sampling = if samples_per_pixel == 3 {
        Some([2, 2])
    } else {
        None
    };
    compress_block(
        pixels,
        BlockEncodingOptions {
            byte_order: ByteOrder::LittleEndian,
            compression: TiffCompression::Jpeg,
            predictor: Predictor::None,
            samples_per_pixel,
            row_width_pixels: width,
            jpeg_options: Some(&jpeg_opts),
            jpeg_sampling: sampling,
            deflate_level: None,
        },
        0,
    )
    .expect("synthetic JPEG encoding should succeed")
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
        .expect("failed to execute gdalinfo");
    assert!(
        output.status.success(),
        "gdalinfo failed on {}: {}",
        tif_path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("gdalinfo output should be valid JSON")
}

#[test]
fn jpeg_validation_and_decoding() {
    // 1. Valid synthetic 256x256 RGB JPEG
    let solid_rgb = RgbTile::solid(180, 90, 45);
    let jpeg_bytes = make_synthetic_jpeg(solid_rgb.as_slice(), TILE_SIZE, 3, 95);
    assert_eq!(&jpeg_bytes[..2], &[0xFF, 0xD8]);
    assert_eq!(&jpeg_bytes[jpeg_bytes.len() - 2..], &[0xFF, 0xD9]);

    let decoded = validate_and_decode_jpeg(&jpeg_bytes).expect("valid 256x256 JPEG must decode");
    assert_eq!(decoded.data.len(), RGB_TILE_BYTES);
    let center = decoded.pixel(128, 128);
    assert!((center[0] as i16 - 180).abs() <= 4, "R={}", center[0]);
    assert!((center[1] as i16 - 90).abs() <= 4, "G={}", center[1]);
    assert!((center[2] as i16 - 45).abs() <= 4, "B={}", center[2]);

    // 2. Trailing ASCII whitespace after EOI is tolerated
    let mut padded = jpeg_bytes.clone();
    padded.extend_from_slice(b"  \r\n");
    let decoded_padded =
        validate_and_decode_jpeg(&padded).expect("JPEG with trailing whitespace should decode");
    assert_eq!(decoded_padded.data.len(), RGB_TILE_BYTES);

    // 3. Grayscale (Luma) 256x256 JPEG expands to RGB8
    let gray_pixels = vec![142u8; TILE_SIZE * TILE_SIZE];
    let gray_jpeg = make_synthetic_jpeg(&gray_pixels, TILE_SIZE, 1, 95);
    let decoded_gray =
        validate_and_decode_jpeg(&gray_jpeg).expect("grayscale 256x256 JPEG should expand to RGB");
    assert_eq!(decoded_gray.data.len(), RGB_TILE_BYTES);
    let gp = decoded_gray.pixel(64, 64);
    assert_eq!(gp[0], gp[1]);
    assert_eq!(gp[1], gp[2]);
    assert!((gp[0] as i16 - 142).abs() <= 3, "gray={gp:?}");

    // 4. Truncated JPEG (missing EOI) rejected
    let truncated = &jpeg_bytes[..jpeg_bytes.len() - 10];
    let err = validate_and_decode_jpeg(truncated).unwrap_err();
    assert_eq!(err.code, ErrorCode::Protocol);
    assert!(
        err.message.contains("EOI") || err.message.contains("truncated"),
        "unexpected error message: {}",
        err.message
    );

    // 5. HTML soft-block page rejected
    let html = b"  <!DOCTYPE html><html><head><title>429</title></head><body>Too Many Requests</body></html>";
    let err = validate_and_decode_jpeg(html).unwrap_err();
    assert_eq!(err.code, ErrorCode::Protocol);
    assert!(
        err.message.contains("HTML"),
        "expected HTML rejection, got: {}",
        err.message
    );

    // 6. Wrong dimensions (128x128) rejected
    let small_rgb = vec![100u8; 128 * 128 * 3];
    let small_jpeg = make_synthetic_jpeg(&small_rgb, 128, 3, 90);
    let err = validate_and_decode_jpeg(&small_jpeg).unwrap_err();
    assert_eq!(err.code, ErrorCode::Protocol);
    assert!(
        err.message.contains("128x128"),
        "expected dimension error, got: {}",
        err.message
    );
}

#[test]
fn crop_and_upscale_parent_y_flip_four_quadrants() {
    // Construct a 256x256 parent tile with 4 distinct quadrant colors:
    // Image y=0 is North, y=255 is South; x=0 is West, x=255 is East.
    // - NW (top-left,     x < 128, y < 128)  -> Keyhole child '3' (row=2r+1, col=2c)
    // - NE (top-right,    x >= 128, y < 128) -> Keyhole child '2' (row=2r+1, col=2c+1)
    // - SW (bottom-left,  x < 128, y >= 128) -> Keyhole child '0' (row=2r,   col=2c)
    // - SE (bottom-right, x >= 128, y >= 128)-> Keyhole child '1' (row=2r,   col=2c+1)
    const COLOR_NW: [u8; 3] = [220, 20, 20]; // Red
    const COLOR_NE: [u8; 3] = [20, 220, 20]; // Green
    const COLOR_SW: [u8; 3] = [20, 20, 220]; // Blue
    const COLOR_SE: [u8; 3] = [220, 220, 20]; // Yellow

    let mut parent_data = vec![0u8; RGB_TILE_BYTES];
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let color = match (x < 128, y < 128) {
                (true, true) => COLOR_NW,
                (false, true) => COLOR_NE,
                (true, false) => COLOR_SW,
                (false, false) => COLOR_SE,
            };
            let idx = (y * TILE_SIZE + x) * 3;
            parent_data[idx..idx + 3].copy_from_slice(&color);
        }
    }

    let parent = KeyholeTile::from_path("0301").unwrap();
    let cases = [
        ("03010", COLOR_SW, "SW=0"),
        ("03011", COLOR_SE, "SE=1"),
        ("03012", COLOR_NE, "NE=2"),
        ("03013", COLOR_NW, "NW=3"),
    ];

    for mode in [ResampleMode::Nearest, ResampleMode::Bilinear] {
        for (child_path, expected_color, label) in cases {
            let child = KeyholeTile::from_path(child_path).unwrap();
            let cropped = crop_and_upscale_parent(&parent_data, &parent, &child, mode)
                .unwrap_or_else(|e| panic!("{label} ({mode:?}) failed: {e}"));
            assert_eq!(cropped.data.len(), RGB_TILE_BYTES);

            // Every pixel in the upscaled tile must match the exact quadrant color.
            for y in [0, 1, 64, 127, 128, 254, 255] {
                for x in [0, 1, 64, 127, 128, 254, 255] {
                    assert_eq!(
                        cropped.pixel(x, y),
                        expected_color,
                        "Mismatch for {label} ({mode:?}) at ({x}, {y})"
                    );
                }
            }
        }
    }

    // Verify 2-level ancestor fallback (dim_scale = 4, side = 64)
    let grand_sw = KeyholeTile::from_path("030100").unwrap();
    let grand_ne = KeyholeTile::from_path("030122").unwrap();
    assert_eq!(
        crop_and_upscale_parent(&parent_data, &parent, &grand_sw, ResampleMode::Nearest)
            .unwrap()
            .pixel(100, 100),
        COLOR_SW
    );
    assert_eq!(
        crop_and_upscale_parent(&parent_data, &parent, &grand_ne, ResampleMode::Bilinear)
            .unwrap()
            .pixel(100, 100),
        COLOR_NE
    );

    // Non-ancestor must be rejected
    let unrelated = KeyholeTile::from_path("03020").unwrap();
    let err = crop_and_upscale_parent(&parent_data, &parent, &unrelated, ResampleMode::Nearest)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
}

#[test]
fn raster_grid_spec_zero_drift_z18_and_z23() {
    // Small ~100m bbox around Beijing (no overflow at z18 or z23!)
    let bbox = BBox::new(116.3910, 39.9050, 116.3920, 39.9060).unwrap();

    for level in [18u8, 23u8] {
        let grid = RasterGridSpec::from_bbox(&bbox, level).unwrap();
        let expected_global_px: u64 = 256u64 << level;
        assert_eq!(grid.global_px, expected_global_px);
        if level == 23 {
            // 256 << 23 = 2_147_483_648, which overflows signed i32!
            assert!(grid.global_px > i32::MAX as u64);
        }

        let expected_px_size = 360.0 / (expected_global_px as f64);
        assert_eq!(grid.pixel_size, expected_px_size);
        assert_eq!(
            grid.geotransform,
            [
                grid.origin_x,
                grid.pixel_size,
                0.0,
                grid.origin_y,
                0.0,
                -grid.pixel_size
            ]
        );

        // Zero-drift check: origin_x and origin_y lie on exact integer global pixel boundaries.
        let snapped_x = (grid.origin_x + 180.0) / grid.pixel_size;
        let snapped_y = (180.0 - grid.origin_y) / grid.pixel_size;
        assert!(
            (snapped_x - grid.raster_x0 as f64).abs() < 1e-6,
            "level {level}: origin_x not pixel-aligned: {snapped_x} vs {}",
            grid.raster_x0
        );
        assert!(
            (snapped_y - grid.raster_y0 as f64).abs() < 1e-6,
            "level {level}: origin_y not pixel-aligned: {snapped_y} vs {}",
            grid.raster_y0
        );

        // Raster bounds fully cover input bbox with < 1px padding on each edge.
        let rb = grid.bounds();
        assert!(rb.west <= bbox.west + 1e-12);
        assert!(rb.east >= bbox.east - 1e-12);
        assert!(rb.north >= bbox.north - 1e-12);
        assert!(rb.south <= bbox.south + 1e-12);
        assert!(bbox.west - rb.west <= grid.pixel_size + 1e-12);
        assert!(rb.east - bbox.east <= grid.pixel_size + 1e-12);
        assert!(rb.north - bbox.north <= grid.pixel_size + 1e-12);
        assert!(bbox.south - rb.south <= grid.pixel_size + 1e-12);
    }

    // Antimeridian crossing bbox (west=179.9, east=-179.9 -> spans 0.2 deg across 180)
    let am_bbox = BBox::new(179.9, -17.0, -179.9, -16.8).unwrap();
    let am_grid = RasterGridSpec::from_bbox(&am_bbox, 12).unwrap();
    let expected_px = (0.2 / am_grid.pixel_size).ceil() as u32;
    assert!(
        (am_grid.width as i64 - expected_px as i64).abs() <= 2,
        "antimeridian width={} expected~={expected_px}",
        am_grid.width
    );
    assert!(am_grid.height > 0);
}

#[test]
fn streaming_geotiff_writer_rgb_rgba_deflate_jpeg_and_gdalinfo() {
    let tmp = TempDir::new().unwrap();
    let level = 10u8;

    // Pick a 2x2 Keyhole tile neighborhood and crop a non-tile-aligned bbox inside it
    // so both width & height span > 256 px (e.g. ~320x300) across 2x2 TIFF blocks.
    let base_tile = KeyholeTile::from_lon_lat(116.4, 39.9, level).unwrap();
    let r0 = base_tile.row;
    let c0 = base_tile.col;
    let t_sw = KeyholeTile::from_row_col(r0, c0, level).unwrap();
    let t_se = KeyholeTile::from_row_col(r0, c0 + 1, level).unwrap();
    let t_nw = KeyholeTile::from_row_col(r0 + 1, c0, level).unwrap();
    let t_ne = KeyholeTile::from_row_col(r0 + 1, c0 + 1, level).unwrap();

    let b_sw = t_sw.bounds();
    let b_ne = t_ne.bounds();
    let step = b_sw.east - b_sw.west;
    let bbox = BBox::new(
        b_sw.west + 0.4 * step,
        b_sw.south + 0.4 * step,
        b_ne.east - 0.35 * step,
        b_ne.north - 0.45 * step,
    )
    .unwrap();
    let grid = RasterGridSpec::from_bbox(&bbox, level).unwrap();
    assert!(grid.width > 256 && grid.width < 512, "width={}", grid.width);
    assert!(
        grid.height > 256 && grid.height < 512,
        "height={}",
        grid.height
    );
    assert_eq!(grid.tiles_across(), 2);
    assert_eq!(grid.tiles_down(), 2);

    let rgb_sw = RgbTile::solid(40, 80, 200);
    let rgb_se = RgbTile::solid(200, 180, 40);
    let rgb_nw = RgbTile::solid(210, 50, 60);
    let rgb_ne = RgbTile::solid(50, 200, 90);
    let all_tiles: Vec<(KeyholeTile, &RgbTile)> = vec![
        (t_sw.clone(), &rgb_sw),
        (t_se.clone(), &rgb_se),
        (t_nw.clone(), &rgb_nw),
        (t_ne.clone(), &rgb_ne),
    ];

    // 1. 3-band RGB Deflate + world file
    let rgb_deflate_path = tmp.path().join("rgb_deflate.tif");
    let mut writer = StreamingGeoTiffWriter::create(
        &rgb_deflate_path,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Deflate,
            alpha: false,
            bigtiff: BigTiffMode::Auto,
            world_file: true,
        },
    )
    .unwrap();
    for stripe in 0..grid.tiles_down() {
        writer
            .write_stripe_from_tiles(stripe, &all_tiles, None)
            .unwrap();
    }
    let report = writer.finish().unwrap();
    assert_eq!(report.width, grid.width);
    assert_eq!(report.height, grid.height);
    assert_eq!(report.bands, 3);
    assert!(report.bytes_written > 0);
    assert_eq!(report.crs, "EPSG:4326");
    let tfw_path = report
        .world_file_path
        .expect("world file should be created");
    assert!(tfw_path.is_file());
    let tfw_text = std::fs::read_to_string(&tfw_path).unwrap();
    let tfw_lines: Vec<f64> = tfw_text
        .lines()
        .map(|l| l.trim().parse::<f64>().unwrap())
        .collect();
    assert_eq!(tfw_lines.len(), 6);
    assert!((tfw_lines[0] - grid.pixel_size).abs() < 1e-12);
    assert!((tfw_lines[3] + grid.pixel_size).abs() < 1e-12);
    assert!((tfw_lines[4] - (grid.origin_x + 0.5 * grid.pixel_size)).abs() < 1e-12);
    assert!((tfw_lines[5] - (grid.origin_y - 0.5 * grid.pixel_size)).abs() < 1e-12);

    // 2. 4-band RGBA Deflate with 1 missing tile + polygon AOI clip
    let rgba_path = tmp.path().join("rgba_deflate.tif");
    let partial_tiles: Vec<(KeyholeTile, &RgbTile)> = vec![
        (t_sw.clone(), &rgb_sw),
        (t_nw.clone(), &rgb_nw),
        (t_ne.clone(), &rgb_ne),
        // t_se intentionally omitted -> alpha=0 in SE quadrant!
    ];
    let w = bbox.east - bbox.west;
    let h = bbox.north - bbox.south;
    // Triangle polygon AOI inside the raster to verify polygon masking (alpha=255 inside, alpha=0 outside).
    let wkt = format!(
        "POLYGON(({} {}, {} {}, {} {}, {} {}))",
        bbox.west + 0.1 * w,
        bbox.south + 0.1 * h,
        bbox.east - 0.1 * w,
        bbox.south + 0.1 * h,
        bbox.west + 0.5 * w,
        bbox.north - 0.1 * h,
        bbox.west + 0.1 * w,
        bbox.south + 0.1 * h,
    );
    let clip_aoi = Aoi::from_wkt_str(&wkt).unwrap();
    let mut writer_rgba = StreamingGeoTiffWriter::create(
        &rgba_path,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Deflate,
            alpha: true,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
        },
    )
    .unwrap();
    for stripe in 0..grid.tiles_down() {
        writer_rgba
            .write_stripe_from_tiles(stripe, &partial_tiles, Some(&clip_aoi))
            .unwrap();
    }
    let report_rgba = writer_rgba.finish().unwrap();
    assert_eq!(report_rgba.bands, 4);

    // 3. 3-band RGB JPEG-in-TIFF
    let jpeg_tif_path = tmp.path().join("rgb_jpeg.tif");
    let mut writer_jpeg = StreamingGeoTiffWriter::create(
        &jpeg_tif_path,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Jpeg { quality: 85 },
            alpha: false,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
        },
    )
    .unwrap();
    for stripe in 0..grid.tiles_down() {
        writer_jpeg
            .write_stripe_from_tiles(stripe, &all_tiles, None)
            .unwrap();
    }
    let _ = writer_jpeg.finish().unwrap();

    // 4. 3-band RGB Zstd + ForceBigTiff
    let zstd_big_path = tmp.path().join("rgb_zstd_big.tif");
    let mut writer_zstd = StreamingGeoTiffWriter::create(
        &zstd_big_path,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Zstd,
            alpha: false,
            bigtiff: BigTiffMode::ForceBigTiff,
            world_file: false,
        },
    )
    .unwrap();
    for stripe in 0..grid.tiles_down() {
        writer_zstd
            .write_stripe_from_tiles(stripe, &all_tiles, None)
            .unwrap();
    }
    let _ = writer_zstd.finish().unwrap();

    // 5. Reject 4-band RGBA with JPEG compression cleanly
    let bad_path = tmp.path().join("bad_rgba_jpeg.tif");
    let err = StreamingGeoTiffWriter::create(
        &bad_path,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Jpeg { quality: 85 },
            alpha: true,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
        },
    )
    .err()
    .expect("RGBA + JPEG must be rejected");
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(!bad_path.exists());

    // 6. Preview PNG helper
    let preview_path = tmp.path().join("preview.png");
    let preview_src = vec![128u8; 400 * 200 * 3];
    let (pw, ph) = write_preview_png(&preview_path, &preview_src, 400, 200, 3, 100).unwrap();
    assert_eq!((pw, ph), (100, 50));
    let png_bytes = std::fs::read(&preview_path).unwrap();
    let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
    let reader = decoder.read_info().unwrap();
    assert_eq!(reader.info().width, 100);
    assert_eq!(reader.info().height, 50);

    // 7. GDAL verification via `gdalinfo -json -stats` (if installed)
    if let Some(gdalinfo) = find_gdalinfo() {
        eprintln!("[gdalinfo] verifying outputs using {}", gdalinfo.display());
        for (label, path, expected_bands) in [
            ("rgb_deflate", &rgb_deflate_path, 3usize),
            ("rgba_deflate", &rgba_path, 4usize),
            ("rgb_jpeg", &jpeg_tif_path, 3usize),
            ("rgb_zstd_big", &zstd_big_path, 3usize),
        ] {
            let info = run_gdalinfo_json(&gdalinfo, path);

            // Assert size
            let size = info["size"].as_array().unwrap();
            assert_eq!(size[0].as_u64().unwrap(), u64::from(grid.width), "{label}");
            assert_eq!(size[1].as_u64().unwrap(), u64::from(grid.height), "{label}");

            // Assert EPSG:4326 CRS
            let wkt = info["coordinateSystem"]["wkt"]
                .as_str()
                .expect("CRS WKT must be present");
            assert!(
                wkt.contains("4326") && wkt.contains("WGS 84"),
                "{label}: expected EPSG:4326 WGS 84 WKT, got: {wkt}"
            );

            // Assert exact GeoTransform
            let gt = info["geoTransform"].as_array().unwrap();
            assert_eq!(gt.len(), 6);
            for (i, (got_val, &exp)) in gt.iter().zip(grid.geotransform.iter()).enumerate() {
                let got = got_val.as_f64().unwrap();
                assert!(
                    (got - exp).abs() < 1e-12,
                    "{label}: geoTransform[{i}] mismatch: got {got}, expected {exp}"
                );
            }

            // Assert 256x256 tiled blocks and valid stats
            let bands = info["bands"].as_array().unwrap();
            assert_eq!(bands.len(), expected_bands, "{label}");
            for (bi, band) in bands.iter().enumerate() {
                let block = band["block"].as_array().unwrap();
                assert_eq!(
                    (block[0].as_u64().unwrap(), block[1].as_u64().unwrap()),
                    (256, 256),
                    "{label} band {bi}: expected 256x256 tile blocks"
                );
                let max_val = band["maximum"].as_f64().unwrap();
                assert!(
                    max_val > 0.0,
                    "{label} band {bi}: expected non-zero pixel max"
                );
            }

            if expected_bands == 4 {
                let alpha_band = &bands[3];
                assert_eq!(
                    alpha_band["colorInterpretation"].as_str().unwrap(),
                    "Alpha",
                    "{label}: band 4 should be Alpha"
                );
                assert_eq!(alpha_band["minimum"].as_f64().unwrap(), 0.0);
                assert_eq!(alpha_band["maximum"].as_f64().unwrap(), 255.0);
            }
        }

        // 8. Verify optional gdalwarp reprojection to EPSG:3857
        if let Some(warp_bin) = discover_gdalwarp(None) {
            eprintln!(
                "[gdalwarp] verifying EPSG:3857 reprojection using {}",
                warp_bin.display()
            );
            let warped_path = tmp.path().join("warped_3857.tif");
            reproject_with_gdalwarp(
                &rgb_deflate_path,
                &warped_path,
                "EPSG:3857",
                Some(&warp_bin),
            )
            .unwrap();
            let warped_info = run_gdalinfo_json(&gdalinfo, &warped_path);
            let wkt = warped_info["coordinateSystem"]["wkt"].as_str().unwrap();
            assert!(
                wkt.contains("3857") || wkt.contains("Pseudo-Mercator"),
                "expected EPSG:3857 after gdalwarp, got: {wkt}"
            );
        }
    }
}

#[test]
fn xyz_reprojection_and_png_encoding() {
    // Web Mercator XYZ tile z=4, x=13, y=6 (covers part of East Asia / Pacific)
    let (z, x, y) = (4u8, 13u32, 6u32);
    let bounds = xyz_tile_bounds(z, x, y).unwrap();
    let aoi = Aoi::from_bbox(bounds);
    let kh_tiles = aoi.tiles_for_zoom(z).unwrap();
    assert!(!kh_tiles.is_empty());

    let paint = RgbTile::solid(70, 140, 210);
    let refs: Vec<(KeyholeTile, &RgbTile)> = kh_tiles.iter().map(|t| (t.clone(), &paint)).collect();

    let rgba = render_xyz_rgba(z, x, y, &refs).unwrap();
    assert_eq!(rgba.len(), TILE_SIZE * TILE_SIZE * 4);

    // Every pixel inside the XYZ tile should be opaque with color (70, 140, 210, 255)
    for idx in (0..rgba.len()).step_by(4) {
        assert_eq!(&rgba[idx..idx + 4], &[70, 140, 210, 255]);
    }

    let png_bytes = encode_rgba_png(&rgba, 256, 256).unwrap();
    assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");

    let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
    let mut reader = decoder.read_info().unwrap();
    assert_eq!(reader.info().width, 256);
    assert_eq!(reader.info().height, 256);
    assert_eq!(reader.info().color_type, png::ColorType::Rgba);
    let mut decoded_buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut decoded_buf).unwrap();
    assert_eq!(&decoded_buf[..info.buffer_size()], rgba.as_slice());
}

#[test]
fn tile_buffer_pool_reuse_and_pixel_exactness() {
    // Non-uniform RGB pattern so pixel comparison is non-trivial.
    let mut pattern = vec![0u8; RGB_TILE_BYTES];
    for y in 0..TILE_SIZE {
        for x in 0..TILE_SIZE {
            let idx = (y * TILE_SIZE + x) * 3;
            pattern[idx] = x as u8;
            pattern[idx + 1] = y as u8;
            pattern[idx + 2] = ((x + y) / 2) as u8;
        }
    }
    let rgb_jpeg = make_synthetic_jpeg(&pattern, TILE_SIZE, 3, 92);
    let baseline = validate_and_decode_jpeg(&rgb_jpeg).unwrap();

    let pool = TileBufferPool::new(2);
    assert!(pool.is_empty());
    assert_eq!(pool.max_buffers(), 2);

    // 1. Decode into pooled buffer, verify pixel-exactness, then drop -> buffer returns to pool.
    let first_ptr = {
        let pooled = validate_and_decode_jpeg_pooled(&rgb_jpeg, &pool).unwrap();
        assert_eq!(pooled.as_rgb_tile(), &baseline);
        assert_eq!(pool.len(), 0);
        pooled.data.as_ptr() as usize
    };
    assert_eq!(pool.len(), 1, "buffer must be returned to pool on drop");

    // 2. Subsequent decode reuses the exact same heap buffer allocation (zero 196 KiB churn).
    {
        let pooled2 = validate_and_decode_jpeg_pooled(&rgb_jpeg, &pool).unwrap();
        assert_eq!(pooled2.as_rgb_tile(), &baseline);
        assert_eq!(
            pooled2.data.as_ptr() as usize,
            first_ptr,
            "second decode should reuse recycled buffer pointer"
        );
        assert_eq!(pool.len(), 0);
    }
    assert_eq!(pool.len(), 1);

    // 3. Grayscale 256x256 JPEG also decodes bit-identically via pool.
    let gray_pixels: Vec<u8> = (0..(TILE_SIZE * TILE_SIZE))
        .map(|i| (i % 251) as u8)
        .collect();
    let gray_jpeg = make_synthetic_jpeg(&gray_pixels, TILE_SIZE, 1, 95);
    let baseline_gray = validate_and_decode_jpeg(&gray_jpeg).unwrap();
    {
        let pooled_gray = validate_and_decode_jpeg_pooled(&gray_jpeg, &pool).unwrap();
        assert_eq!(pooled_gray.as_rgb_tile(), &baseline_gray);
    }
    assert_eq!(pool.len(), 1);

    // 4. Capacity cap is strictly enforced (max_buffers = 2).
    {
        let t1 = validate_and_decode_jpeg_pooled(&rgb_jpeg, &pool).unwrap();
        let t2 = validate_and_decode_jpeg_pooled(&rgb_jpeg, &pool).unwrap();
        let t3 = validate_and_decode_jpeg_pooled(&rgb_jpeg, &pool).unwrap();
        let t4 = validate_and_decode_jpeg_pooled(&rgb_jpeg, &pool).unwrap();
        assert_eq!(pool.len(), 0);
        drop((t1, t2, t3, t4));
    }
    assert_eq!(
        pool.len(),
        2,
        "pool must never exceed max_buffers capacity (2)"
    );

    // 5. Invalid JPEG returns error and does not leak or corrupt pool.
    let err = validate_and_decode_jpeg_pooled(&rgb_jpeg[..rgb_jpeg.len() - 8], &pool).unwrap_err();
    assert_eq!(err.code, ErrorCode::Protocol);
    assert_eq!(pool.len(), 2);
}

#[test]
fn deflate_geotiff_zlib_rs_predictor_roundtrip_and_pixel_exactness() {
    let tmp = TempDir::new().unwrap();
    let level = 10u8;

    let base_tile = KeyholeTile::from_lon_lat(116.4, 39.9, level).unwrap();
    let r0 = base_tile.row;
    let c0 = base_tile.col;
    let t_sw = KeyholeTile::from_row_col(r0, c0, level).unwrap();
    let t_se = KeyholeTile::from_row_col(r0, c0 + 1, level).unwrap();
    let t_nw = KeyholeTile::from_row_col(r0 + 1, c0, level).unwrap();
    let t_ne = KeyholeTile::from_row_col(r0 + 1, c0 + 1, level).unwrap();

    // Tile-aligned 512x512 grid so every pixel of all 4 gradient tiles is represented exactly.
    let bbox = BBox::new(
        t_sw.bounds().west + 1e-6,
        t_sw.bounds().south + 1e-6,
        t_ne.bounds().east - 1e-6,
        t_ne.bounds().north - 1e-6,
    )
    .unwrap();
    let grid = RasterGridSpec::from_bbox_snapped_to_tiles(&bbox, level).unwrap();
    assert_eq!((grid.width, grid.height), (512, 512));

    // Construct non-uniform gradient tiles to exercise Horizontal Differencing Predictor=2 thoroughly.
    let make_grad = |r_off: u8, g_off: u8, b_off: u8| -> RgbTile {
        let mut data = vec![0u8; RGB_TILE_BYTES];
        for y in 0..TILE_SIZE {
            for x in 0..TILE_SIZE {
                let idx = (y * TILE_SIZE + x) * 3;
                data[idx] = (x as u8).wrapping_add(r_off);
                data[idx + 1] = (y as u8).wrapping_add(g_off);
                data[idx + 2] = ((x ^ y) as u8).wrapping_add(b_off);
            }
        }
        RgbTile::new(data).unwrap()
    };
    let rgb_sw = make_grad(10, 20, 30);
    let rgb_se = make_grad(40, 50, 60);
    let rgb_nw = make_grad(70, 80, 90);
    let rgb_ne = make_grad(100, 110, 120);

    // Compute exact expected per-band mean across all 4 tiles.
    let mut band_sum = [0u64; 3];
    let mut band_min = [255u8; 3];
    let mut band_max = [0u8; 3];
    for tile in [&rgb_sw, &rgb_se, &rgb_nw, &rgb_ne] {
        for px in tile.data.as_chunks::<3>().0 {
            for c in 0..3 {
                band_sum[c] += u64::from(px[c]);
                band_min[c] = band_min[c].min(px[c]);
                band_max[c] = band_max[c].max(px[c]);
            }
        }
    }
    let total_px = (512 * 512) as f64;
    let expected_mean: [f64; 3] = [
        band_sum[0] as f64 / total_px,
        band_sum[1] as f64 / total_px,
        band_sum[2] as f64 / total_px,
    ];

    let all_tiles: Vec<(KeyholeTile, &RgbTile)> = vec![
        (t_sw, &rgb_sw),
        (t_se, &rgb_se),
        (t_nw, &rgb_nw),
        (t_ne, &rgb_ne),
    ];

    let out_path = tmp.path().join("grad_deflate_zlib_rs.tif");
    let mut writer = StreamingGeoTiffWriter::create(
        &out_path,
        grid,
        GeoTiffWriterOptions {
            compression: Compression::Deflate,
            alpha: false,
            bigtiff: BigTiffMode::Auto,
            world_file: false,
        },
    )
    .unwrap();
    for stripe in 0..grid.tiles_down() {
        writer
            .write_stripe_from_tiles(stripe, &all_tiles, None)
            .unwrap();
    }
    let report = writer.finish().unwrap();
    assert_eq!((report.width, report.height), (512, 512));

    if let Some(gdalinfo) = find_gdalinfo() {
        let output = Command::new(&gdalinfo)
            .arg("-json")
            .arg("-stats")
            .arg(&out_path)
            .output()
            .expect("failed to execute gdalinfo");
        assert!(
            output.status.success(),
            "gdalinfo failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "gdalinfo emitted unexpected warnings: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            info["metadata"]["IMAGE_STRUCTURE"]["COMPRESSION"]
                .as_str()
                .unwrap(),
            "DEFLATE"
        );
        let bands = info["bands"].as_array().unwrap();
        assert_eq!(bands.len(), 3);
        for c in 0..3 {
            assert_eq!(
                bands[c]["minimum"].as_f64().unwrap(),
                f64::from(band_min[c])
            );
            assert_eq!(
                bands[c]["maximum"].as_f64().unwrap(),
                f64::from(band_max[c])
            );
            let got_mean = bands[c]["mean"].as_f64().unwrap();
            assert!(
                (got_mean - expected_mean[c]).abs() < 1e-6,
                "band {c} mean mismatch: got {got_mean}, expected {}",
                expected_mean[c]
            );
        }
    }
}

#[test]
fn raw_jpeg_passthrough_geotiff_and_gdalinfo_verification() {
    let tmp = TempDir::new().unwrap();
    let level = 10u8;

    let base_tile = KeyholeTile::from_lon_lat(116.4, 39.9, level).unwrap();
    let r0 = base_tile.row;
    let c0 = base_tile.col;
    let t_sw = KeyholeTile::from_row_col(r0, c0, level).unwrap();
    let t_se = KeyholeTile::from_row_col(r0, c0 + 1, level).unwrap();
    let t_nw = KeyholeTile::from_row_col(r0 + 1, c0, level).unwrap();
    let t_ne = KeyholeTile::from_row_col(r0 + 1, c0 + 1, level).unwrap();

    // Non-tile-aligned bbox inside the 2x2 Keyhole tile neighborhood.
    let b_sw = t_sw.bounds();
    let b_ne = t_ne.bounds();
    let step = b_sw.east - b_sw.west;
    let bbox = BBox::new(
        b_sw.west + 0.3 * step,
        b_sw.south + 0.3 * step,
        b_ne.east - 0.3 * step,
        b_ne.north - 0.3 * step,
    )
    .unwrap();

    // Non-aligned grid must be rejected by create_jpeg_passthrough.
    let unaligned = RasterGridSpec::from_bbox(&bbox, level).unwrap();
    assert!(!unaligned.is_tile_aligned());
    let err = StreamingGeoTiffWriter::create_jpeg_passthrough(
        tmp.path().join("should_fail.tif"),
        unaligned,
        JpegPassthroughOptions::default(),
    )
    .err()
    .expect("unaligned grid must be rejected for raw-JPEG pass-through");
    assert_eq!(err.code, ErrorCode::InvalidInput);

    // Tile-snapped grid covers bbox with exact 256px tile alignment (512x512 -> 2x2 tiles).
    let grid = RasterGridSpec::from_bbox_snapped_to_tiles(&bbox, level).unwrap();
    assert!(grid.is_tile_aligned());
    assert_eq!((grid.width, grid.height), (512, 512));
    assert_eq!((grid.tiles_across(), grid.tiles_down()), (2, 2));
    let rb = grid.bounds();
    assert!(rb.west <= bbox.west + 1e-12);
    assert!(rb.east >= bbox.east - 1e-12);
    assert!(rb.north >= bbox.north - 1e-12);
    assert!(rb.south <= bbox.south + 1e-12);

    // Verify 1-to-1 Keyhole tile -> TIFF block mapping (row_max is top stripe 0).
    assert_eq!(grid.tile_block_coords(&t_nw), Some((0, 0)));
    assert_eq!(grid.tile_block_coords(&t_ne), Some((1, 0)));
    assert_eq!(grid.tile_block_coords(&t_sw), Some((0, 1)));
    assert_eq!(grid.tile_block_coords(&t_se), Some((1, 1)));

    // Encode 4 distinct 256x256 Keyhole JPEGs (standard YCbCr 4:2:0).
    let jpg_sw = make_synthetic_jpeg(RgbTile::solid(40, 80, 200).as_slice(), TILE_SIZE, 3, 90);
    let jpg_se = make_synthetic_jpeg(RgbTile::solid(200, 180, 40).as_slice(), TILE_SIZE, 3, 90);
    let jpg_nw = make_synthetic_jpeg(RgbTile::solid(210, 50, 60).as_slice(), TILE_SIZE, 3, 90);
    let jpg_ne = make_synthetic_jpeg(RgbTile::solid(50, 200, 90).as_slice(), TILE_SIZE, 3, 90);

    // Verify lightweight SOF header inspection (no pixel decode).
    let hdr = inspect_jpeg_header(&jpg_sw).unwrap();
    assert_eq!((hdr.width, hdr.height, hdr.components), (256, 256, 3));
    assert_eq!(hdr.ycbcr_subsampling, [2, 2]);
    assert!(!hdr.is_rgb);

    // Compute exact expected RGB stats by decoding the 4 raw JPEGs.
    let decoded_tiles = [
        validate_and_decode_jpeg(&jpg_nw).unwrap(),
        validate_and_decode_jpeg(&jpg_ne).unwrap(),
        validate_and_decode_jpeg(&jpg_sw).unwrap(),
        validate_and_decode_jpeg(&jpg_se).unwrap(),
    ];
    let mut sum = [0u64; 3];
    for t in &decoded_tiles {
        for px in t.data.as_chunks::<3>().0 {
            sum[0] += u64::from(px[0]);
            sum[1] += u64::from(px[1]);
            sum[2] += u64::from(px[2]);
        }
    }
    let expected_mean = [
        sum[0] as f64 / (512.0 * 512.0),
        sum[1] as f64 / (512.0 * 512.0),
        sum[2] as f64 / (512.0 * 512.0),
    ];

    let raw_tiles: Vec<(KeyholeTile, &[u8])> = vec![
        (t_nw.clone(), jpg_nw.as_slice()),
        (t_ne.clone(), jpg_ne.as_slice()),
        (t_sw.clone(), jpg_sw.as_slice()),
        (t_se.clone(), jpg_se.as_slice()),
    ];

    let passthrough_path = tmp.path().join("raw_jpeg_passthrough.tif");
    let mut writer = StreamingGeoTiffWriter::create_jpeg_passthrough(
        &passthrough_path,
        grid,
        JpegPassthroughOptions {
            bigtiff: BigTiffMode::Auto,
            world_file: false,
            ycbcr_subsampling: hdr.ycbcr_subsampling,
            is_rgb: hdr.is_rgb,
        },
    )
    .unwrap();
    for stripe in 0..grid.tiles_down() {
        let n = writer
            .write_raw_jpeg_tile_stripe(stripe, &raw_tiles)
            .unwrap();
        assert_eq!(n, 2);
    }
    let report = writer.finish().unwrap();
    assert_eq!((report.width, report.height, report.bands), (512, 512, 3));
    assert_eq!(report.crs, "EPSG:4326");

    // Also test sparse stripe (1 missing tile filled with blank JPEG).
    let sparse_path = tmp.path().join("raw_jpeg_passthrough_sparse.tif");
    let sparse_tiles: Vec<(KeyholeTile, &[u8])> = vec![
        (t_nw, jpg_nw.as_slice()),
        (t_ne, jpg_ne.as_slice()),
        (t_sw, jpg_sw.as_slice()),
        // t_se omitted -> blank black JPEG synthesized
    ];
    let mut sparse_writer = StreamingGeoTiffWriter::create_jpeg_passthrough(
        &sparse_path,
        grid,
        JpegPassthroughOptions::default(),
    )
    .unwrap();
    assert_eq!(
        sparse_writer
            .write_raw_jpeg_tile_stripe(0, &sparse_tiles)
            .unwrap(),
        2
    );
    assert_eq!(
        sparse_writer
            .write_raw_jpeg_tile_stripe(1, &sparse_tiles)
            .unwrap(),
        1
    );
    sparse_writer.finish().unwrap();

    // Verify with real gdalinfo -json -stats (zero stderr warnings!).
    if let Some(gdalinfo) = find_gdalinfo() {
        let output = Command::new(&gdalinfo)
            .arg("-json")
            .arg("-stats")
            .arg(&passthrough_path)
            .output()
            .expect("failed to execute gdalinfo");
        assert!(
            output.status.success(),
            "gdalinfo failed on raw-JPEG pass-through GeoTIFF: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "gdalinfo emitted warnings on raw-JPEG pass-through GeoTIFF: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

        let size = info["size"].as_array().unwrap();
        assert_eq!(size[0].as_u64().unwrap(), 512);
        assert_eq!(size[1].as_u64().unwrap(), 512);

        let wkt = info["coordinateSystem"]["wkt"].as_str().unwrap();
        assert!(wkt.contains("4326") && wkt.contains("WGS 84"));

        let gt = info["geoTransform"].as_array().unwrap();
        for (i, (got_val, &exp)) in gt.iter().zip(grid.geotransform.iter()).enumerate() {
            let got = got_val.as_f64().unwrap();
            assert!(
                (got - exp).abs() < 1e-12,
                "passthrough geoTransform[{i}] mismatch: got {got}, expected {exp}"
            );
        }

        let comp_str = info["metadata"]["IMAGE_STRUCTURE"]["COMPRESSION"]
            .as_str()
            .unwrap();
        assert!(
            comp_str == "YCbCr JPEG" || comp_str == "JPEG",
            "expected JPEG compression metadata, got {comp_str:?}"
        );

        let bands = info["bands"].as_array().unwrap();
        assert_eq!(bands.len(), 3);
        for c in 0..3 {
            let block = bands[c]["block"].as_array().unwrap();
            assert_eq!(
                (block[0].as_u64().unwrap(), block[1].as_u64().unwrap()),
                (256, 256)
            );
            let got_mean = bands[c]["mean"].as_f64().unwrap();
            // Allow <= 1.0 tolerance for libjpeg-turbo vs zune-jpeg YCbCr->RGB IDCT rounding.
            assert!(
                (got_mean - expected_mean[c]).abs() <= 1.0,
                "band {c} mean mismatch: gdal={got_mean}, decoded={}",
                expected_mean[c]
            );
        }

        // Verify sparse pass-through GeoTIFF also opens cleanly with zero warnings.
        let sparse_out = Command::new(&gdalinfo)
            .arg("-json")
            .arg("-stats")
            .arg(&sparse_path)
            .output()
            .expect("failed to execute gdalinfo on sparse pass-through");
        assert!(
            sparse_out.status.success(),
            "gdalinfo failed on sparse pass-through: {}",
            String::from_utf8_lossy(&sparse_out.stderr)
        );
        assert!(
            sparse_out.stderr.is_empty(),
            "gdalinfo emitted warnings on sparse pass-through: {}",
            String::from_utf8_lossy(&sparse_out.stderr)
        );
    }
}
