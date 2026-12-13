use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn gehi_bin() -> &'static str {
    env!("CARGO_BIN_EXE_gehi")
}

fn run_gehi(args: &[&str], cache_dir: &Path) -> Output {
    Command::new(gehi_bin())
        .args(args)
        .env("GEHI_CACHE_DIR", cache_dir)
        .env_remove("GEHI_PROXIES")
        .output()
        .expect("failed to execute gehi binary")
}

fn parse_stdout_json(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "stdout was not valid JSON ({e}):\nSTDOUT:\n{stdout}\nSTDERR:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_envelope_shape(v: &Value, expected_ok: bool, expected_cmd: &str) {
    assert_eq!(v["ok"], expected_ok, "unexpected ok flag: {v}");
    assert_eq!(v["schema_version"], "1", "unexpected schema_version: {v}");
    assert_eq!(v["command"], expected_cmd, "unexpected command: {v}");
    assert!(v["warnings"].is_array(), "warnings must be array: {v}");
    assert!(v["telemetry"].is_object(), "telemetry must be object: {v}");
    assert!(
        v["telemetry"]["elapsed_ms"].is_u64(),
        "telemetry.elapsed_ms must be u64: {v}"
    );
    if expected_ok {
        assert!(v["error"].is_null(), "error must be null on success: {v}");
        assert!(
            !v["data"].is_null(),
            "data must be non-null on success: {v}"
        );
    } else {
        assert!(v["data"].is_null(), "data must be null on error: {v}");
        let err = &v["error"];
        assert!(err.is_object(), "error must be object on failure: {v}");
        assert!(
            err["code"].as_str().is_some_and(|c| c.starts_with("GEHI_")),
            "error.code must start with GEHI_: {v}"
        );
        assert!(
            err["message"].is_string(),
            "error.message must be string: {v}"
        );
        assert!(
            err["retryable"].is_boolean(),
            "error.retryable must be bool: {v}"
        );
        assert!(err["hint"].is_string(), "error.hint must be string: {v}");
        assert!(
            err.get("details").is_some(),
            "error.details key must be present: {v}"
        );
    }
}

#[test]
fn swapped_lat_lon_returns_exit_code_2_and_valid_json_envelope() {
    let tmp = TempDir::new().unwrap();
    let out = run_gehi(&["dates", "--point", "39.9,116.4"], tmp.path());

    assert_eq!(
        out.status.code(),
        Some(2),
        "swapped lat/lon must return semantic exit code 2"
    );
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "dates");
    assert_eq!(json["error"]["code"], "GEHI_INVALID_INPUT");
    assert_eq!(json["error"]["retryable"], false);
    let hint = json["error"]["hint"].as_str().unwrap_or("");
    assert!(
        hint.to_ascii_lowercase().contains("swap") || hint.to_ascii_lowercase().contains("lon"),
        "hint should guide lon,lat ordering, got: {hint}"
    );
}

#[test]
fn plan_max_tiles_budget_exceeded_returns_exit_code_4_without_network() {
    let tmp = TempDir::new().unwrap();
    // Large 1x1 degree bbox at zoom 18 is hundreds of thousands of tiles -> must fail fast locally.
    let out = run_gehi(
        &[
            "plan",
            "--bbox",
            "116.0,39.0,117.0,40.0",
            "-z",
            "18",
            "--max-tiles",
            "100",
        ],
        tmp.path(),
    );

    assert_eq!(
        out.status.code(),
        Some(4),
        "budget exceeded must return semantic exit code 4"
    );
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "plan");
    assert_eq!(json["error"]["code"], "GEHI_BUDGET_EXCEEDED");
    assert_eq!(json["error"]["retryable"], false);
    assert_eq!(json["error"]["details"]["max_tiles"], 100);
    assert!(
        json["error"]["details"]["recommended_zoom"].is_u64(),
        "recommended_zoom should be reported: {json}"
    );
    // Confirm engine was never even constructed (zero network calls).
    assert!(
        json["telemetry"].get("engine").is_none(),
        "budget guardrail must trigger before network/engine init"
    );
}

#[test]
fn download_max_tiles_budget_exceeded_with_negative_bbox_returns_exit_code_4_without_network() {
    let tmp = TempDir::new().unwrap();
    let out_tif = tmp.path().join("sf.tif");
    let out_str = out_tif.to_str().unwrap();

    // Leading negative longitude tests clap allow_hyphen_values as well.
    let out = run_gehi(
        &[
            "download",
            "--bbox",
            "-122.6,37.6,-122.0,38.0",
            "-z",
            "18",
            "--max-tiles",
            "50",
            "-o",
            out_str,
        ],
        tmp.path(),
    );

    assert_eq!(out.status.code(), Some(4));
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "download");
    assert_eq!(json["error"]["code"], "GEHI_BUDGET_EXCEEDED");
    assert!(
        !out_tif.exists(),
        "output file must not be created on budget error"
    );
}

#[test]
fn cache_stats_defaults_to_meta_only_and_never_creates_tiles_sqlite() {
    let tmp = TempDir::new().unwrap();
    let out = run_gehi(&["cache", "stats"], tmp.path());

    assert_eq!(
        out.status.code(),
        Some(0),
        "cache stats must succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, true, "cache.stats");
    assert_eq!(json["data"]["mode"], "meta_only");
    assert!(
        json["data"]["l2_meta"].is_object(),
        "l2_meta must be active in default MetaOnly mode: {json}"
    );
    assert!(
        json["data"]["l3_tiles"].is_null(),
        "l3_tiles must be null in default MetaOnly mode: {json}"
    );
    assert!(
        tmp.path().join("meta.sqlite").exists(),
        "meta.sqlite should exist in MetaOnly mode"
    );
    assert!(
        !tmp.path().join("tiles.sqlite").exists(),
        "tiles.sqlite MUST NOT be created in default MetaOnly mode"
    );

    // Also verify cache clear --scope meta and cache prune do not create tiles.sqlite
    let clear_out = run_gehi(&["cache", "clear", "--scope", "meta"], tmp.path());
    assert_eq!(clear_out.status.code(), Some(0));
    let clear_json = parse_stdout_json(&clear_out);
    assert_envelope_shape(&clear_json, true, "cache.clear");
    assert_eq!(clear_json["data"]["scope"], "meta");
    assert_eq!(clear_json["data"]["cleared"], true);
    assert!(!tmp.path().join("tiles.sqlite").exists());

    let prune_out = run_gehi(&["cache", "prune", "--max-gb", "1.0"], tmp.path());
    assert_eq!(prune_out.status.code(), Some(0));
    let prune_json = parse_stdout_json(&prune_out);
    assert_envelope_shape(&prune_json, true, "cache.prune");
    assert!(!tmp.path().join("tiles.sqlite").exists());
}

#[test]
fn format_text_renders_human_readable_output_and_errors() {
    let tmp = TempDir::new().unwrap();
    let out = run_gehi(&["--format", "text", "cache", "stats"], tmp.path());

    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Cache Stats"),
        "expected human-readable cache stats, got:\n{stdout}"
    );
    assert!(
        stdout.contains("L3 tiles.sqlite: disabled"),
        "expected L3 disabled line, got:\n{stdout}"
    );
    assert!(
        !stdout.trim_start().starts_with('{'),
        "--format text should not output JSON envelope"
    );

    // Text mode error goes to stderr with exit code 2
    let err_out = run_gehi(
        &["--format", "text", "dates", "--point", "39.9,116.4"],
        tmp.path(),
    );
    assert_eq!(err_out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&err_out.stderr);
    assert!(
        stderr.contains("GEHI_INVALID_INPUT"),
        "text error should include error code on stderr, got:\n{stderr}"
    );
    assert!(
        err_out.stdout.is_empty(),
        "text error should not write to stdout"
    );
}

#[test]
fn overwrite_protection_refuses_existing_output_without_flag() {
    let tmp = TempDir::new().unwrap();
    let existing = tmp.path().join("existing.tif");
    std::fs::write(&existing, b"original-sentinel-bytes").unwrap();
    let out_str = existing.to_str().unwrap();

    let out = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--date",
            "2020-05-01",
            "-o",
            out_str,
        ],
        tmp.path(),
    );

    assert_eq!(
        out.status.code(),
        Some(7),
        "overwrite refusal should exit with GEHI_IO (7)"
    );
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "download");
    assert_eq!(json["error"]["code"], "GEHI_IO");
    assert!(
        json["error"]["hint"]
            .as_str()
            .unwrap_or("")
            .contains("--overwrite"),
        "hint should mention --overwrite: {json}"
    );
    // Original file must remain completely untouched
    let content = std::fs::read(&existing).unwrap();
    assert_eq!(content, b"original-sentinel-bytes");
}

#[test]
fn invalid_cli_args_emit_json_error_envelope_with_exit_code_2() {
    let tmp = TempDir::new().unwrap();
    let out = run_gehi(&["download", "--unknown-flag-xyz"], tmp.path());

    assert_eq!(out.status.code(), Some(2));
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "cli");
    assert_eq!(json["error"]["code"], "GEHI_INVALID_INPUT");
}

#[test]
fn batch_overwrite_protection_and_validation_work_without_network() {
    let tmp = TempDir::new().unwrap();
    let existing = tmp.path().join("already_there.tif");
    std::fs::write(&existing, b"keep-me").unwrap();

    let tasks_file = tmp.path().join("tasks.jsonl");
    let line = serde_json::json!({
        "id": "job-1",
        "bbox": "116.39,39.90,116.40,39.91",
        "zoom": 15,
        "date": "2020-05-01",
        "output": existing
    });
    std::fs::write(&tasks_file, format!("{line}\n")).unwrap();

    let out = run_gehi(
        &["batch", "--tasks", tasks_file.to_str().unwrap()],
        tmp.path(),
    );
    assert_eq!(out.status.code(), Some(7));
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "batch");
    assert_eq!(json["error"]["code"], "GEHI_IO");
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
}

#[test]
fn dump_max_tiles_budget_exceeded_returns_exit_code_4_without_network() {
    let tmp = TempDir::new().unwrap();
    let dump_dir = tmp.path().join("dumped");
    let out = run_gehi(
        &[
            "dump",
            "--bbox",
            "116.0,39.0,117.0,40.0",
            "-z",
            "18",
            "--max-tiles",
            "25",
            "-o",
            dump_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );

    assert_eq!(out.status.code(), Some(4));
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "dump");
    assert_eq!(json["error"]["code"], "GEHI_BUDGET_EXCEEDED");
    assert!(!dump_dir.exists());
}

#[test]
fn catalog_subcommand_budget_and_date_validation_work_without_network() {
    let tmp = TempDir::new().unwrap();
    // 1. --from > --to fails fast with exit code 2
    let bad_dates = run_gehi(
        &[
            "catalog",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--from",
            "2022-01-01",
            "--to",
            "2020-01-01",
        ],
        tmp.path(),
    );
    assert_eq!(bad_dates.status.code(), Some(2));
    let bad_json = parse_stdout_json(&bad_dates);
    assert_envelope_shape(&bad_json, false, "catalog");
    assert_eq!(bad_json["error"]["code"], "GEHI_INVALID_INPUT");

    // 2. Budget guardrail triggers locally with exit code 4 (zero network)
    let budget_out = run_gehi(
        &[
            "catalog",
            "--bbox",
            "116.0,39.0,117.0,40.0",
            "-z",
            "18",
            "--max-tiles",
            "100",
        ],
        tmp.path(),
    );
    assert_eq!(budget_out.status.code(), Some(4));
    let budget_json = parse_stdout_json(&budget_out);
    assert_envelope_shape(&budget_json, false, "catalog");
    assert_eq!(budget_json["error"]["code"], "GEHI_BUDGET_EXCEEDED");
}

#[test]
fn source_wayback_zoom_and_budget_guardrails_work_without_network() {
    let tmp = TempDir::new().unwrap();
    // Wayback max zoom is 23 -> z=25 must fail with GEHI_INVALID_INPUT (exit 2)
    let zoom_out = run_gehi(
        &[
            "plan",
            "--source",
            "wayback",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "25",
        ],
        tmp.path(),
    );
    assert_eq!(zoom_out.status.code(), Some(2));
    let zoom_json = parse_stdout_json(&zoom_out);
    assert_envelope_shape(&zoom_json, false, "plan");
    assert_eq!(zoom_json["error"]["code"], "GEHI_INVALID_INPUT");

    // Wayback tile budget triggers locally with GEHI_BUDGET_EXCEEDED (exit 4)
    let budget_out = run_gehi(
        &[
            "plan",
            "--source",
            "wayback",
            "--bbox",
            "116.0,39.0,117.0,40.0",
            "-z",
            "16",
            "--max-tiles",
            "50",
        ],
        tmp.path(),
    );
    assert_eq!(budget_out.status.code(), Some(4));
    let budget_json = parse_stdout_json(&budget_out);
    assert_envelope_shape(&budget_json, false, "plan");
    assert_eq!(budget_json["error"]["code"], "GEHI_BUDGET_EXCEEDED");

    // download --source all must be rejected cleanly
    let out_tif = tmp.path().join("all.tif");
    let dl_all = run_gehi(
        &[
            "download",
            "--source",
            "all",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "-o",
            out_tif.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(dl_all.status.code(), Some(2));
    let dl_all_json = parse_stdout_json(&dl_all);
    assert_envelope_shape(&dl_all_json, false, "download");
    assert_eq!(dl_all_json["error"]["code"], "GEHI_INVALID_INPUT");
}

#[test]
fn proxy_file_plaintext_json_and_toml_parse_and_validate() {
    let tmp = TempDir::new().unwrap();

    // Valid plaintext proxy file + --include-direct works with offline `cache stats`
    let txt_path = tmp.path().join("proxies.txt");
    std::fs::write(
        &txt_path,
        "# comment line\nhttp://127.0.0.1:8080\nsocks5://127.0.0.1:1080\n",
    )
    .unwrap();
    let ok_txt = run_gehi(
        &[
            "--proxy-file",
            txt_path.to_str().unwrap(),
            "--include-direct",
            "cache",
            "stats",
        ],
        tmp.path(),
    );
    assert_eq!(
        ok_txt.status.code(),
        Some(0),
        "plaintext --proxy-file failed: {}",
        String::from_utf8_lossy(&ok_txt.stdout)
    );

    // Valid TOML proxy file
    let toml_path = tmp.path().join("proxies.toml");
    std::fs::write(
        &toml_path,
        "include_direct = true\n[[egresses]]\nname = \"p1\"\nproxy_url = \"http://127.0.0.1:8081\"\n",
    )
    .unwrap();
    let ok_toml = run_gehi(
        &[
            "--proxy-file",
            toml_path.to_str().unwrap(),
            "cache",
            "stats",
        ],
        tmp.path(),
    );
    assert_eq!(ok_toml.status.code(), Some(0));

    // Empty/invalid proxy file returns exit code 2
    let empty_path = tmp.path().join("empty.txt");
    std::fs::write(&empty_path, "   \n").unwrap();
    let bad_file = run_gehi(
        &[
            "--proxy-file",
            empty_path.to_str().unwrap(),
            "cache",
            "stats",
        ],
        tmp.path(),
    );
    assert_eq!(bad_file.status.code(), Some(2));
    let bad_json = parse_stdout_json(&bad_file);
    assert_envelope_shape(&bad_json, false, "cache.stats");
    assert_eq!(bad_json["error"]["code"], "GEHI_INVALID_INPUT");
}

#[test]
fn pack_gpkg_and_mbtiles_validation_and_overwrite_guards() {
    let tmp = TempDir::new().unwrap();

    // 1. Existing .gpkg refuses overwrite without --overwrite
    let existing_gpkg = tmp.path().join("out.gpkg");
    std::fs::write(&existing_gpkg, b"gpkg-sentinel").unwrap();
    let gpkg_out = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--pack",
            "gpkg",
            "-o",
            existing_gpkg.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(gpkg_out.status.code(), Some(7));
    let gpkg_json = parse_stdout_json(&gpkg_out);
    assert_envelope_shape(&gpkg_json, false, "download");
    assert_eq!(gpkg_json["error"]["code"], "GEHI_IO");
    assert_eq!(std::fs::read(&existing_gpkg).unwrap(), b"gpkg-sentinel");

    // 2. Existing .mbtiles refuses overwrite without --overwrite
    let existing_mbt = tmp.path().join("out.mbtiles");
    std::fs::write(&existing_mbt, b"mbt-sentinel").unwrap();
    let mbt_out = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--pack",
            "mbtiles",
            "-o",
            existing_mbt.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(mbt_out.status.code(), Some(7));
    let mbt_json = parse_stdout_json(&mbt_out);
    assert_envelope_shape(&mbt_json, false, "download");
    assert_eq!(mbt_json["error"]["code"], "GEHI_IO");

    // 3. Multi-date --pack mbtiles is rejected cleanly with exit code 2
    let mbt_multi = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--date",
            "2020-05-01,2021-05-01",
            "--pack",
            "mbtiles",
            "-o",
            tmp.path().join("multi.mbtiles").to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(mbt_multi.status.code(), Some(2));
    let mbt_multi_json = parse_stdout_json(&mbt_multi);
    assert_envelope_shape(&mbt_multi_json, false, "download");
    assert_eq!(mbt_multi_json["error"]["code"], "GEHI_INVALID_INPUT");
}

#[test]
fn sidecar_overwrite_guards_block_existing_tfw_provenance_and_preview_png() {
    let tmp = TempDir::new().unwrap();

    // 1. Existing .tfw sidecar blocks download when --world-file is set
    let tif1 = tmp.path().join("scene1.tif");
    let tfw1 = tif1.with_extension("tfw");
    std::fs::write(&tfw1, b"tfw-sentinel").unwrap();
    let out1 = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--world-file",
            "-o",
            tif1.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(out1.status.code(), Some(7));
    let j1 = parse_stdout_json(&out1);
    assert_envelope_shape(&j1, false, "download");
    assert_eq!(j1["error"]["code"], "GEHI_IO");
    assert_eq!(std::fs::read(&tfw1).unwrap(), b"tfw-sentinel");

    // 2. Existing .provenance.json sidecar blocks download when --provenance is set
    let tif2 = tmp.path().join("scene2.tif");
    let prov2 = tif2.with_extension("provenance.json");
    std::fs::write(&prov2, b"{}").unwrap();
    let out2 = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--provenance",
            "-o",
            tif2.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(out2.status.code(), Some(7));
    let j2 = parse_stdout_json(&out2);
    assert_envelope_shape(&j2, false, "download");
    assert_eq!(j2["error"]["code"], "GEHI_IO");

    // 3. Existing --preview-png blocks download without --overwrite
    let tif3 = tmp.path().join("scene3.tif");
    let png3 = tmp.path().join("preview3.png");
    std::fs::write(&png3, b"png-sentinel").unwrap();
    let out3 = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--preview-png",
            png3.to_str().unwrap(),
            "-o",
            tif3.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(out3.status.code(), Some(7));
    let j3 = parse_stdout_json(&out3);
    assert_envelope_shape(&j3, false, "download");
    assert_eq!(j3["error"]["code"], "GEHI_IO");
    assert_eq!(std::fs::read(&png3).unwrap(), b"png-sentinel");
}

#[test]
fn batch_resume_skips_completed_ledger_tasks_offline() {
    let tmp = TempDir::new().unwrap();
    let job_dir = tmp.path().join("job1");
    std::fs::create_dir_all(&job_dir).unwrap();

    // Create a completed output file and mark it Done in job_state.jsonl
    let done_tif = tmp.path().join("done_task.tif");
    std::fs::write(&done_tif, b"already-completed-geotiff-bytes").unwrap();

    let ledger_entry = serde_json::json!({
        "task_id": "t-done",
        "status": "done",
        "out_path": done_tif,
        "retryable": false,
        "updated_at_utc": "2026-01-01T00:00:00Z"
    });
    std::fs::write(job_dir.join("job_state.jsonl"), format!("{ledger_entry}\n")).unwrap();

    let tasks_file = tmp.path().join("tasks.jsonl");
    let task_line = serde_json::json!({
        "id": "t-done",
        "bbox": "116.39,39.90,116.40,39.91",
        "zoom": 15,
        "date": "2020-05-01",
        "output": done_tif
    });
    std::fs::write(&tasks_file, format!("{task_line}\n")).unwrap();

    // Resuming should skip the already-done task completely offline and succeed with 0 network calls!
    let out = run_gehi(
        &[
            "batch",
            "--manifest",
            tasks_file.to_str().unwrap(),
            "--resume",
            job_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "batch --resume should succeed offline when all tasks are done: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, true, "batch");
    assert_eq!(json["data"]["total"], 1);
    assert_eq!(json["data"]["succeeded"], 1);
    assert_eq!(json["data"]["failed"], 0);
    assert_eq!(json["data"]["results"][0]["ok"], true);
}

#[test]
fn batch_pack_gpkg_resume_skips_completed_ledger_tasks_offline() {
    let tmp = TempDir::new().unwrap();
    let job_dir = tmp.path().join("job_gpkg");
    let out_dir = tmp.path().join("gpkg_out");
    std::fs::create_dir_all(&job_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    // Create a completed <feature_id>.gpkg and mark it Done in job_state.jsonl
    let done_gpkg = out_dir.join("feat_001.gpkg");
    std::fs::write(&done_gpkg, b"already-completed-gpkg-bytes").unwrap();

    let ledger_entry = serde_json::json!({
        "task_id": "feat_001",
        "status": "done",
        "out_path": done_gpkg,
        "retryable": false,
        "updated_at_utc": "2026-01-01T00:00:00Z"
    });
    std::fs::write(job_dir.join("job_state.jsonl"), format!("{ledger_entry}\n")).unwrap();

    let tasks_file = tmp.path().join("tasks.jsonl");
    let t1 = serde_json::json!({
        "id": "feat_001@2020-05-01",
        "bbox": "116.39,39.90,116.40,39.91",
        "zoom": 15,
        "date": "2020-05-01",
        "output": out_dir.join("feat_001_2020-05-01.tif")
    });
    let t2 = serde_json::json!({
        "id": "feat_001@2021-05-01",
        "bbox": "116.39,39.90,116.40,39.91",
        "zoom": 15,
        "date": "2021-05-01",
        "output": out_dir.join("feat_001_2021-05-01.tif")
    });
    std::fs::write(&tasks_file, format!("{t1}\n{t2}\n")).unwrap();

    // Resuming --pack gpkg must skip the completed group offline without overwrite error or HTTP!
    let out = run_gehi(
        &[
            "batch",
            "--manifest",
            tasks_file.to_str().unwrap(),
            "--out-dir",
            out_dir.to_str().unwrap(),
            "--pack",
            "gpkg",
            "--resume",
            job_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "batch --pack gpkg --resume should succeed offline when all groups are done: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, true, "batch");
    assert_eq!(json["data"]["total"], 1);
    assert_eq!(json["data"]["succeeded"], 1);
    assert_eq!(json["data"]["failed"], 0);
    assert_eq!(json["data"]["results"][0]["id"], "feat_001");
    assert_eq!(json["data"]["results"][0]["ok"], true);
    assert!(job_dir.join("failed_tasks.jsonl").is_file());
    assert!(job_dir.join("failed_tasks.csv").is_file());
}

#[test]
fn cache_stats_reports_existing_tiles_sqlite_even_under_default_meta_mode() {
    let tmp = TempDir::new().unwrap();

    // First create tiles.sqlite via explicit --cache full
    let init_full = run_gehi(&["--cache", "full", "cache", "stats"], tmp.path());
    assert_eq!(init_full.status.code(), Some(0));
    assert!(tmp.path().join("tiles.sqlite").exists());

    // Now query `cache stats` under DEFAULT --cache meta: mode stays meta_only, AND l3_tiles is reported!
    let stats_meta = run_gehi(&["cache", "stats"], tmp.path());
    assert_eq!(stats_meta.status.code(), Some(0));
    let json = parse_stdout_json(&stats_meta);
    assert_envelope_shape(&json, true, "cache.stats");
    assert_eq!(json["data"]["mode"], "meta_only");
    assert!(
        json["data"]["l3_tiles"].is_object(),
        "existing tiles.sqlite should be reported even in default meta mode: {json}"
    );
    assert!(
        json["data"]["l3_tiles"]["file_bytes"].as_u64().is_some(),
        "l3_tiles.file_bytes should be reported: {json}"
    );
}

#[test]
fn dump_wayback_zoom_budget_and_source_all_guardrails_work_without_network() {
    let tmp = TempDir::new().unwrap();
    let dump_dir = tmp.path().join("wb_dump");

    // 1. Wayback zoom > 23 must fail fast with GEHI_INVALID_INPUT (exit 2)
    let bad_zoom = run_gehi(
        &[
            "dump",
            "--source",
            "wayback",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "24",
            "-o",
            dump_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(bad_zoom.status.code(), Some(2));
    let j_zoom = parse_stdout_json(&bad_zoom);
    assert_envelope_shape(&j_zoom, false, "dump");
    assert_eq!(j_zoom["error"]["code"], "GEHI_INVALID_INPUT");

    // 2. Wayback --max-tiles budget guardrail triggers offline with exit 4
    let bad_budget = run_gehi(
        &[
            "dump",
            "--source",
            "wayback",
            "--bbox",
            "116.0,39.0,117.0,40.0",
            "-z",
            "16",
            "--max-tiles",
            "25",
            "-o",
            dump_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(bad_budget.status.code(), Some(4));
    let j_budget = parse_stdout_json(&bad_budget);
    assert_envelope_shape(&j_budget, false, "dump");
    assert_eq!(j_budget["error"]["code"], "GEHI_BUDGET_EXCEEDED");

    // 3. dump --source all is rejected cleanly with exit 2
    let bad_all = run_gehi(
        &[
            "dump",
            "--source",
            "all",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "-o",
            dump_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(bad_all.status.code(), Some(2));
    let j_all = parse_stdout_json(&bad_all);
    assert_envelope_shape(&j_all, false, "dump");
    assert_eq!(j_all["error"]["code"], "GEHI_INVALID_INPUT");
    assert!(!dump_dir.exists());
}

#[test]
fn download_stac_overwrite_guard_blocks_existing_stac_sidecar_offline() {
    let tmp = TempDir::new().unwrap();

    // 1. Google single GeoTIFF with pre-existing <out>.stac.json fails fast (exit 7 / GEHI_IO)
    let tif_g = tmp.path().join("scene_g.tif");
    let stac_g = tif_g.with_extension("stac.json");
    std::fs::write(&stac_g, b"stac-google-sentinel").unwrap();
    let out_g = run_gehi(
        &[
            "download",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--stac",
            "-o",
            tif_g.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(out_g.status.code(), Some(7));
    let jg = parse_stdout_json(&out_g);
    assert_envelope_shape(&jg, false, "download");
    assert_eq!(jg["error"]["code"], "GEHI_IO");
    assert_eq!(std::fs::read(&stac_g).unwrap(), b"stac-google-sentinel");
    assert!(!tif_g.exists());

    // 2. Wayback single GeoTIFF with pre-existing <out>.stac.json fails fast (exit 7 / GEHI_IO)
    let tif_w = tmp.path().join("scene_w.tif");
    let stac_w = tif_w.with_extension("stac.json");
    std::fs::write(&stac_w, b"stac-wayback-sentinel").unwrap();
    let out_w = run_gehi(
        &[
            "download",
            "--source",
            "wayback",
            "--bbox",
            "116.39,39.90,116.40,39.91",
            "-z",
            "15",
            "--stac",
            "-o",
            tif_w.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(out_w.status.code(), Some(7));
    let jw = parse_stdout_json(&out_w);
    assert_envelope_shape(&jw, false, "download");
    assert_eq!(jw["error"]["code"], "GEHI_IO");
    assert_eq!(std::fs::read(&stac_w).unwrap(), b"stac-wayback-sentinel");
    assert!(!tif_w.exists());
}

#[test]
fn batch_source_all_rejects_gpkg_and_resumes_mixed_dual_source_offline() {
    let tmp = TempDir::new().unwrap();
    let job_dir = tmp.path().join("mixed_job");
    std::fs::create_dir_all(&job_dir).unwrap();

    let g_tif = tmp.path().join("task_google.tif");
    let w_tif = tmp.path().join("task_wayback.tif");
    std::fs::write(&g_tif, b"done-google-tif").unwrap();
    std::fs::write(&w_tif, b"done-wayback-tif").unwrap();

    let tasks_file = tmp.path().join("mixed_tasks.jsonl");
    let line_g = serde_json::json!({
        "id": "mix-google",
        "source": "google",
        "bbox": "116.39,39.90,116.40,39.91",
        "zoom": 15,
        "date": "2020-05-01",
        "output": g_tif
    });
    let line_w = serde_json::json!({
        "id": "mix-wayback",
        "source": "wayback",
        "bbox": "116.39,39.90,116.40,39.91",
        "zoom": 15,
        "date": "2022-08-01",
        "output": w_tif
    });
    std::fs::write(&tasks_file, format!("{line_g}\n{line_w}\n")).unwrap();

    // 1. --source all with --pack gpkg must be rejected with GEHI_INVALID_INPUT (exit 2)
    let bad_gpkg = run_gehi(
        &[
            "batch",
            "--manifest",
            tasks_file.to_str().unwrap(),
            "--source",
            "all",
            "--pack",
            "gpkg",
            "--out-dir",
            tmp.path().join("gpkg_out").to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(bad_gpkg.status.code(), Some(2));
    let j_gpkg = parse_stdout_json(&bad_gpkg);
    assert_envelope_shape(&j_gpkg, false, "batch");
    assert_eq!(j_gpkg["error"]["code"], "GEHI_INVALID_INPUT");

    // 2. --source all with --pack tif + --resume skips both Google and Wayback done tasks offline!
    let led_g = serde_json::json!({
        "task_id": "mix-google",
        "status": "done",
        "out_path": g_tif,
        "retryable": false,
        "updated_at_utc": "2026-01-01T00:00:00Z"
    });
    let led_w = serde_json::json!({
        "task_id": "mix-wayback",
        "status": "done",
        "out_path": w_tif,
        "retryable": false,
        "updated_at_utc": "2026-01-01T00:00:00Z"
    });
    std::fs::write(
        job_dir.join("job_state.jsonl"),
        format!("{led_g}\n{led_w}\n"),
    )
    .unwrap();

    let ok_resume = run_gehi(
        &[
            "batch",
            "--manifest",
            tasks_file.to_str().unwrap(),
            "--source",
            "all",
            "--pack",
            "tif",
            "--resume",
            job_dir.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(
        ok_resume.status.code(),
        Some(0),
        "mixed dual-source batch --resume should succeed offline: stdout={} stderr={}",
        String::from_utf8_lossy(&ok_resume.stdout),
        String::from_utf8_lossy(&ok_resume.stderr)
    );
    let j_res = parse_stdout_json(&ok_resume);
    assert_envelope_shape(&j_res, true, "batch");
    assert_eq!(j_res["data"]["total"], 2);
    assert_eq!(j_res["data"]["succeeded"], 2);
    assert_eq!(j_res["data"]["failed"], 0);
    assert_eq!(j_res["data"]["results"][0]["id"], "mix-google");
    assert_eq!(j_res["data"]["results"][1]["id"], "mix-wayback");
    assert_eq!(j_res["data"]["results"][0]["ok"], true);
    assert_eq!(j_res["data"]["results"][1]["ok"], true);
}

#[test]
fn serve_handshake_health_and_watch_stdin_clean_exit() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new().unwrap();
    let mut child = Command::new(gehi_bin())
        .args([
            "--cache",
            "off",
            "--cache-dir",
            tmp.path().to_str().unwrap(),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--watch-stdin",
            "--no-prewarm",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gehi serve");

    let mut stdin_pipe = child.stdin.take().expect("piped stdin");
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout_pipe);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read serve handshake line");

    let handshake: serde_json::Value =
        serde_json::from_str(line.trim()).expect("valid serve handshake JSON");
    assert_eq!(handshake["status"], "ready");
    assert_eq!(handshake["api_version"], 1);
    let port = handshake["port"].as_u64().expect("bound port") as u16;
    assert!(port > 0);
    let token = handshake["token"]
        .as_str()
        .expect("generated auth token")
        .to_owned();
    assert_eq!(token.len(), 32);

    // Probe /api/health over loopback TCP with X-GEHi-Token header
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to gehi serve");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        stream,
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-GEHi-Token: {token}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw_resp = String::new();
    stream.read_to_string(&mut raw_resp).unwrap();
    assert!(
        raw_resp.starts_with("HTTP/1.1 200 OK"),
        "expected 200 OK from /api/health, got: {raw_resp}"
    );
    assert!(raw_resp.contains("\"api_version\":1"));

    // Closing parent stdin triggers clean shutdown via --watch-stdin
    let _ = stdin_pipe.flush();
    drop(stdin_pipe);

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait gehi serve") {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "gehi serve did not exit cleanly within 5s after stdin EOF"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(status.code(), Some(0));
}

#[test]
fn serve_rejects_non_loopback_host_with_no_auth_unless_explicitly_allowed() {
    let tmp = TempDir::new().unwrap();
    let out = run_gehi(
        &["serve", "--host", "0.0.0.0", "--port", "0", "--no-auth"],
        tmp.path(),
    );
    assert_eq!(out.status.code(), Some(2));
    let json = parse_stdout_json(&out);
    assert_envelope_shape(&json, false, "serve");
    assert_eq!(json["error"]["code"], "GEHI_INVALID_INPUT");
}
