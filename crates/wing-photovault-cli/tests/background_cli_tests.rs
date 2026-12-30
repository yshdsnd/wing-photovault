mod common;

use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{wingpv_bin, TestVault};
use wing_photovault_core::ipc::{
    read_bounded_line, write_json_line, DaemonRequest, DaemonResponse, IpcEndpoint, IpcStream,
    MAX_IPC_LINE_BYTES,
};

fn canonical_path_str(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn wait_for_daemon_ready(endpoint: &IpcEndpoint, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(mut stream) = IpcStream::connect(endpoint) {
            if write_json_line(&mut stream, &DaemonRequest::Status).is_ok() {
                let mut reader = BufReader::new(stream);
                if let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES) {
                    if let Ok(resp) = serde_json::from_str::<DaemonResponse>(&line) {
                        if resp.ok {
                            return;
                        }
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for daemon IPC endpoint {}",
            endpoint.display()
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_job_completed(vault: &TestVault, job_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let jobs = vault.run_json(&["jobs", "--all", "--limit", "20"]);
        let found = jobs
            .as_array()
            .and_then(|arr| arr.iter().find(|j| j["job_id"] == job_id));
        if let Some(job) = found {
            let state = job["state"].as_str().unwrap_or("");
            if state == "completed" {
                return;
            }
            if matches!(state, "failed" | "blocked" | "cancelled") {
                panic!("job '{job_id}' ended in unexpected state '{state}': {job}");
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job '{job_id}' to complete (last jobs={jobs})"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn background_scan_standalone_mode_enqueues_and_completes_without_daemon() {
    let vault = TestVault::new("bg-scan-standalone");
    vault.write_file("ssd_hot", "2026/2026_01_01/IMG_0001.JPG", b"photo-bytes-001");

    let submit = vault.run_json(&["scan", "ssd_hot", "-b"]);
    assert_eq!(submit["op_type"], "scan", "submit={submit}");
    assert_eq!(submit["state"], "queued", "submit={submit}");
    assert_eq!(submit["dispatch_mode"], "standalone_worker", "submit={submit}");
    assert!(
        submit.get("card_removal_warning").is_none(),
        "scan should not emit card removal warning: {submit}"
    );
    let job_id = submit["job_id"].as_str().expect("job_id").to_string();

    wait_for_job_completed(&vault, &job_id, Duration::from_secs(15));

    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 1, "stats={stats}");
}

#[test]
fn background_scan_wakes_running_daemon_and_completes() {
    let vault = TestVault::new("bg-scan-daemon");
    vault.write_file("ssd_hot", "2026/2026_02_02/IMG_0002.JPG", b"photo-bytes-002");
    let cat_path = canonical_path_str(&vault.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&cat_path);

    let mut daemon = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--lang",
            "en",
            "--no-pager",
            "--no-color",
            "daemon",
            "run",
            "--interval-ms",
            "100",
            "--idle-interval-ms",
            "5000",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon run");

    wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    let start = Instant::now();
    let submit = vault.run_json(&["scan", "ssd_hot", "-b"]);
    assert_eq!(submit["op_type"], "scan", "submit={submit}");
    assert_eq!(submit["state"], "queued", "submit={submit}");
    assert_eq!(submit["dispatch_mode"], "daemon", "submit={submit}");
    let job_id = submit["job_id"].as_str().expect("job_id").to_string();

    wait_for_job_completed(&vault, &job_id, Duration::from_secs(10));
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "daemon Wake should dispatch promptly without waiting for 5s idle interval ({:?})",
        start.elapsed()
    );

    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true, "stop={stop}");
    assert!(daemon.wait().expect("wait daemon").success());
}

#[test]
fn background_import_emits_card_removal_warning_and_completes() {
    let vault = TestVault::new("bg-import-warning");
    let card_dir = vault.root_dir.join("sd_card");
    fs::create_dir_all(card_dir.join("DCIM/100EOSR5")).unwrap();
    fs::write(
        card_dir.join("DCIM/100EOSR5/IMG_1001.JPG"),
        b"card-photo-bytes-1001",
    )
    .unwrap();
    fs::write(
        card_dir.join("DCIM/100EOSR5/IMG_1002.JPG"),
        b"card-photo-bytes-1002",
    )
    .unwrap();

    // JSON mode includes `card_removal_warning`
    let submit_json = vault.run_json(&[
        "import",
        card_dir.to_str().unwrap(),
        "--to",
        "ssd_hot",
        "-b",
    ]);
    assert_eq!(submit_json["op_type"], "import", "submit={submit_json}");
    assert_eq!(submit_json["priority"], "high", "submit={submit_json}");
    assert_eq!(submit_json["dispatch_mode"], "standalone_worker");
    let warning = submit_json["card_removal_warning"]
        .as_str()
        .expect("card_removal_warning must be present for background import");
    assert!(warning.contains("remove"), "unexpected warning: {warning}");
    let job_id_1 = submit_json["job_id"].as_str().expect("job_id").to_string();
    wait_for_job_completed(&vault, &job_id_1, Duration::from_secs(15));

    // Text mode prints the warning visibly
    let card_dir_2 = vault.root_dir.join("sd_card_2");
    fs::create_dir_all(card_dir_2.join("DCIM/100EOSR5")).unwrap();
    fs::write(
        card_dir_2.join("DCIM/100EOSR5/IMG_2001.JPG"),
        b"card-photo-bytes-2001",
    )
    .unwrap();
    let text_out = vault.run_ok_text(&[
        "import",
        card_dir_2.to_str().unwrap(),
        "--to",
        "ssd_hot",
        "--background",
    ]);
    assert!(
        text_out.contains("WARNING:") && text_out.contains("wingpv jobs follow"),
        "expected card removal warning in text output, got:\n{text_out}"
    );
    let job_id_2 = text_out
        .split("id=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("parse job_id from text output")
        .to_string();
    wait_for_job_completed(&vault, &job_id_2, Duration::from_secs(15));

    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 3, "stats={stats}");
}

#[test]
fn background_rejects_dry_run_unsupported_commands_and_queue_overflow() {
    let vault = TestVault::new("bg-rejections");

    // 1. -b + -n must fail closed
    let verify_dry = vault.run(&["verify", "ssd_hot", "-b", "-n"]);
    assert!(!verify_dry.status.success(), "-b -n must be rejected");
    let stderr_dry = String::from_utf8_lossy(&verify_dry.stderr);
    assert!(
        stderr_dry.contains("dry-run"),
        "unexpected stderr: {stderr_dry}"
    );

    // 2. Unsupported subcommand (find) must fail closed
    let find_bg = vault.run(&["find", "-b"]);
    assert!(!find_bg.status.success(), "find -b must be rejected");

    // 3. Queue overflow ([jobs].max_queued_jobs = 1) must fail closed
    let cfg_raw = fs::read_to_string(&vault.config_path).unwrap();
    let cfg_with_limit = format!("{cfg_raw}\n[jobs]\nmax_queued_jobs = 1\n");
    fs::write(&vault.config_path, cfg_with_limit).unwrap();

    // Hold a live daemon lock without running a dispatcher loop by spawning a daemon that is
    // busy? Simpler: seed 1 queued job in jobs.db, then verify `scan -b` fails queue limit.
    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = wing_photovault_db::JobsDatabase::open_or_create(&jobs_path).unwrap();
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = wing_photovault_db::Database::open_read_only(&vault.db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    jobs_db
        .create_job(&wing_photovault_db::NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#.to_string(),
            priority: wing_photovault_db::JobPriority::Low,
            resume_policy: wing_photovault_db::ResumePolicy::Auto,
            resources: vec![],
        })
        .unwrap();

    let overflow = vault.run(&["scan", "ssd_hot", "-b"]);
    assert!(!overflow.status.success(), "queue overflow must fail closed");
    let stderr_ov = String::from_utf8_lossy(&overflow.stderr);
    assert!(
        stderr_ov.contains("queue is full"),
        "expected queue-full error, got: {stderr_ov}"
    );
}

#[test]
fn default_background_stays_foreground_for_non_tty_and_json_and_foreground_flag() {
    let vault = TestVault::new("bg-default-fg");
    vault.write_file("ssd_hot", "2026/2026_03_03/IMG_0003.JPG", b"photo-bytes-003");

    let cfg_raw = fs::read_to_string(&vault.config_path).unwrap();
    let cfg_default_bg = format!("{cfg_raw}\n[jobs]\ndefault_background = true\n");
    fs::write(&vault.config_path, cfg_default_bg).unwrap();

    // JSON output stays foreground even when default_background = true.
    let json_scan = vault.run_json(&["scan", "ssd_hot"]);
    assert!(
        json_scan.is_array(),
        "expected direct scan report array in foreground JSON mode, got: {json_scan}"
    );
    assert_eq!(json_scan[0]["files_added"], 1);

    // Explicit -f forces foreground text output even when default_background = true.
    let text_scan = vault.run_ok_text(&["scan", "ssd_hot", "-f"]);
    assert!(
        !text_scan.contains("queued background job"),
        "explicit -f must stay foreground, got:\n{text_scan}"
    );
}
