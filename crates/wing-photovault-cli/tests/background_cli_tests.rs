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

#[test]
fn background_import_resolves_relative_source_against_submitter_cwd_not_daemon_cwd() {
    let vault = TestVault::new("bg-import-rel-cwd");
    let cat_path = canonical_path_str(&vault.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&cat_path);

    let dir_a = vault.root_dir.join("dir_a");
    let dir_b = vault.root_dir.join("dir_b");
    fs::create_dir_all(dir_a.join("card")).unwrap();
    fs::create_dir_all(dir_b.join("card")).unwrap();
    fs::write(dir_a.join("card/A.JPG"), b"photo-from-dir-a").unwrap();
    fs::write(dir_b.join("card/B.JPG"), b"photo-from-dir-b").unwrap();

    let mut daemon = Command::new(wingpv_bin())
        .current_dir(&dir_b)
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
        .expect("spawn daemon in dir_b");

    wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    let out = Command::new(wingpv_bin())
        .current_dir(&dir_a)
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--lang",
            "en",
            "--no-pager",
            "--no-color",
            "--format",
            "json",
            "import",
            "card",
            "--to",
            "ssd_hot",
            "-b",
        ])
        .output()
        .expect("submit relative import from dir_a");
    assert!(
        out.status.success(),
        "submit failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let submit: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse submit json");
    assert_eq!(submit["dispatch_mode"], "daemon", "submit={submit}");
    let job_id = submit["job_id"].as_str().expect("job_id").to_string();

    wait_for_job_completed(&vault, &job_id, Duration::from_secs(15));

    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true);
    assert!(daemon.wait().expect("wait daemon").success());

    let found = vault.run_json(&["find", "--limit", "10"]);
    let items = found.as_array().expect("find array");
    assert_eq!(items.len(), 1, "expected only A.JPG, got: {found}");
    let rel = items[0]["rel_path"].as_str().unwrap_or("");
    assert!(rel.ends_with("A.JPG"), "expected A.JPG, got: {rel}");
}

#[test]
fn background_import_rejects_regular_file_and_move_without_yes_blocks_unadopted_job() {
    let vault = TestVault::new("bg-preadoption-block");

    // 1. Regular file passed to `import -b` must fail before enqueuing any job.
    let regular_file = vault.root_dir.join("not_a_dir.jpg");
    fs::write(&regular_file, b"regular-file").unwrap();
    let bad_imp = vault.run(&[
        "import",
        regular_file.to_str().unwrap(),
        "--to",
        "ssd_hot",
        "-b",
    ]);
    assert!(!bad_imp.status.success(), "import regular file must fail");
    let jobs_after_bad = vault.run_json(&["jobs", "--all", "--limit", "20"]);
    assert_eq!(
        jobs_after_bad.as_array().map(Vec::len),
        Some(0),
        "failed pre-check must not enqueue any job: {jobs_after_bad}"
    );

    // 2. Move with an eligible backed-up file and NO --yes must transition to `blocked`
    // (PRE_ADOPTION_FAILED) rather than staying orphaned in `queued`.
    vault.write_file("ssd_hot", "2026/2026_01_01/IMG_MOVE.JPG", b"move-photo-bytes");
    let _ = vault.run_json(&["scan", "ssd_hot"]);
    let _ = vault.run_json(&["backup", "ssd_hot", "--to", "nas_backup", "--yes"]);

    let submit = vault.run_json(&["move", "ssd_hot:2026", "ssd_warm", "-b"]);
    assert_eq!(submit["op_type"], "move", "submit={submit}");
    assert_eq!(submit["state"], "queued", "submit={submit}");
    let job_id = submit["job_id"].as_str().expect("job_id").to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut blocked_job = None;
    while Instant::now() < deadline {
        let jobs = vault.run_json(&["jobs", "--all", "--limit", "20"]);
        if let Some(job) = jobs
            .as_array()
            .and_then(|arr| arr.iter().find(|j| j["job_id"] == job_id))
        {
            if job["state"] != "queued" {
                blocked_job = Some(job.clone());
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let job = blocked_job.expect("unadopted move without --yes must not stay queued");
    assert_eq!(job["state"], "blocked", "job={job}");
    assert_eq!(job["error_code"], "PRE_ADOPTION_FAILED", "job={job}");
    assert!(
        job["message"].as_str().unwrap_or("").contains("--yes"),
        "expected --yes hint in blocked message: {job}"
    );
}

#[test]
fn background_scan_with_bundled_short_flags_completes_cleanly() {
    let vault = TestVault::new("bg-scan-bundled");
    vault.write_file("ssd_hot", "2026/2026_04_04/IMG_0004.JPG", b"bundled-flag-bytes");

    let submit = vault.run_json(&["scan", "ssd_hot", "-bq"]);
    assert_eq!(submit["op_type"], "scan", "submit={submit}");
    assert_eq!(submit["state"], "queued", "submit={submit}");
    assert_eq!(
        submit["worker_argv"],
        serde_json::json!(["scan", "ssd_hot"]),
        "bundled -bq must be stripped from canonical worker_argv: {submit}"
    );
    let job_id = submit["job_id"].as_str().expect("job_id").to_string();
    wait_for_job_completed(&vault, &job_id, Duration::from_secs(15));

    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 1, "stats={stats}");
}

#[test]
fn background_submit_returns_within_timeout_when_daemon_accept_is_stalled() {
    use wing_photovault_core::ipc::IpcListener;
    use wing_photovault_core::safety_lock::{LockRequest, SafetyLockDir};

    let vault = TestVault::new("bg-stalled-daemon-wake");
    let cat_path = canonical_path_str(&vault.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&cat_path);

    // Hold daemon.lock and bind IPC without calling accept().
    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let _daemon_guard = lock_dir
        .try_acquire(&LockRequest::new().with_daemon())
        .expect("acquire daemon lock");
    let _listener = IpcListener::bind(&endpoint).expect("bind stalled listener");
    // On Windows, occupy the single pending named pipe instance so the next connect hits
    // ERROR_PIPE_BUSY until ConnectWaitMode::Timeout expires.
    #[cfg(windows)]
    let _occupied = IpcStream::connect_with_timeout(&endpoint, Duration::from_secs(1))
        .expect("occupy pending pipe instance");

    // On Unix, saturate the bound listener's accept backlog so subsequent connects hit
    // EAGAIN/EWOULDBLOCK or ECONNREFUSED instead of slipping into the backlog unblocked.
    #[cfg(unix)]
    let _occupied = {
        let mut conns = Vec::new();
        for _ in 0..512 {
            match IpcStream::connect_with_timeout(&endpoint, Duration::from_millis(20)) {
                Ok(stream) => conns.push(stream),
                Err(_) => break,
            }
        }
        conns
    };

    let start = Instant::now();
    let submit = vault.run_json(&["scan", "ssd_hot", "-b"]);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "background submit blocked waiting for stalled daemon IPC: {elapsed:?}"
    );
    assert_eq!(submit["state"], "queued", "submit={submit}");
    assert_eq!(
        submit["dispatch_mode"], "queued_for_daemon",
        "submit={submit}"
    );
}

#[test]
fn mini_ui_protocol_v1_and_v2_contract() {
    let vault = TestVault::new("mini-ui-protocol-v2");
    vault.write_file("ssd_hot", "2026/2026_03_03/IMG_0003.JPG", b"photo-bytes-003");

    // v1 accepted, does NOT emit stderr job id marker
    let out_v1 = Command::new(wingpv_bin())
        .args([
            "--mini-ui-protocol=1",
            "--config",
            vault.config_path.to_str().unwrap(),
            "--format",
            "json",
            "scan",
            "ssd_hot",
        ])
        .output()
        .expect("run wingpv v1");
    assert!(
        out_v1.status.success(),
        "v1 stderr={}",
        String::from_utf8_lossy(&out_v1.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out_v1.stderr).contains("WINGPV_MINI_UI_JOB_ID="),
        "v1 must not emit job id marker"
    );
    let _: serde_json::Value =
        serde_json::from_slice(&out_v1.stdout).expect("v1 stdout must remain valid JSON");

    // v2 accepted, emits stderr job id marker, keeps stdout valid JSON
    let out_v2 = Command::new(wingpv_bin())
        .args([
            "--mini-ui-protocol=2",
            "--config",
            vault.config_path.to_str().unwrap(),
            "--format",
            "json",
            "scan",
            "ssd_hot",
        ])
        .output()
        .expect("run wingpv v2");
    let stderr_v2 = String::from_utf8_lossy(&out_v2.stderr);
    assert!(out_v2.status.success(), "v2 stderr={stderr_v2}");
    let marker = stderr_v2
        .lines()
        .find_map(|l| l.strip_prefix("WINGPV_MINI_UI_JOB_ID="))
        .expect("v2 must emit WINGPV_MINI_UI_JOB_ID on stderr");
    assert!(!marker.trim().is_empty(), "job id marker must be non-empty");
    let _: serde_json::Value =
        serde_json::from_slice(&out_v2.stdout).expect("v2 stdout must remain valid JSON");

    // v3 rejected
    let out_v3 = Command::new(wingpv_bin())
        .args([
            "--mini-ui-protocol=3",
            "--config",
            vault.config_path.to_str().unwrap(),
            "stats",
        ])
        .output()
        .expect("run wingpv v3");
    assert!(
        !out_v3.status.success(),
        "unsupported protocol version 3 must be rejected"
    );
}

#[test]
fn foreground_scan_pause_and_resume_completes_without_daemon() {
    let vault = TestVault::new("fg-pause-resume");
    let photo_dir = vault.storage_root("ssd_hot").join("2026");
    fs::create_dir_all(&photo_dir).unwrap();
    for i in 0..120 {
        fs::write(
            photo_dir.join(format!("P{i:04}.JPG")),
            format!("jpeg-body-{i:04}-payload"),
        )
        .unwrap();
    }

    let mut child = Command::new(wingpv_bin())
        .args([
            "--mini-ui-protocol=2",
            "--config",
            vault.config_path.to_str().unwrap(),
            "--format",
            "json",
            "scan",
            "ssd_hot",
            "--cooldown-every",
            "30",
            "--cooldown-secs",
            "1",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn foreground scan");

    let stderr = child.stderr.take().expect("stderr pipe");
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr_thread = std::thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(id) = line.strip_prefix("WINGPV_MINI_UI_JOB_ID=") {
                let _ = tx.send(id.trim().to_string());
            }
        }
    });

    let job_id = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("receive WINGPV_MINI_UI_JOB_ID marker from foreground scan");

    let pause_out = vault.run(&["jobs", "pause", &job_id]);
    assert!(
        pause_out.status.success(),
        "pause stderr={}",
        String::from_utf8_lossy(&pause_out.stderr)
    );
    let _ = stderr_thread.join();

    let out = child.wait_with_output().expect("wait paused scan");
    assert!(
        out.status.success(),
        "paused scan failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let show_paused = vault.run_json(&["jobs", "show", &job_id]);
    assert_eq!(show_paused["job"]["state"], "paused", "show={show_paused}");
    assert_eq!(show_paused["job"]["pause_reason"], "user", "show={show_paused}");
    assert_eq!(show_paused["job"]["resumable"], true, "show={show_paused}");

    let resume_json = vault.run_json(&["jobs", "resume", &job_id]);
    assert_eq!(resume_json["state"], "queued", "resume={resume_json}");
    assert_eq!(
        resume_json["dispatch_mode"], "standalone_worker",
        "resume={resume_json}"
    );

    wait_for_job_completed(&vault, &job_id, Duration::from_secs(30));
    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 120, "stats={stats}");
}

#[test]
fn jobs_resume_interrupted_recovers_eligible_blocks_manual_and_supports_dry_run() {
    let vault = TestVault::new("resume-interrupted-e2e");
    vault.write_file("ssd_hot", "2026/IMG_0100.JPG", b"recovery-photo-0100");
    vault.run_ok(&["scan", "ssd_hot"]);

    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = wing_photovault_db::JobsDatabase::open_or_create(&jobs_path).unwrap();
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = wing_photovault_db::Database::open_read_only(&vault.db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    let lock_dir =
        wing_photovault_core::safety_lock::SafetyLockDir::for_catalog_db(&vault.db_path).unwrap();

    // Seed a recoverable pending journal entry for grp-backup-rec
    let src_bytes = b"recovery-photo-0100";
    let src_hash = blake3::hash(src_bytes).to_hex().to_string();
    let cat_rw = wing_photovault_db::Database::open(&vault.db_path).unwrap();
    cat_rw
        .insert_journal_entry(&wing_photovault_db::JournalEntryInput {
            op_group_id: "grp-backup-rec".to_string(),
            op_type: wing_photovault_db::JournalOpType::Backup,
            state: wing_photovault_db::JournalState::Planned,
            host_id: Some("e2e-test-host".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("2026/IMG_0100.JPG".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("2026/IMG_0100_copy.JPG".to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(src_hash),
            actual_hash: None,
            byte_size: Some(src_bytes.len() as i64),
            error_message: None,
        })
        .unwrap();
    drop(cat_rw);

    let make_dead = |op_type: &str,
                     policy: wing_photovault_db::ResumePolicy,
                     args_json: &str,
                     op_group_id: Option<&str>| {
        let j = jobs_db
            .create_job(&wing_photovault_db::NewJobInput {
                catalog_path: cat_path.clone(),
                catalog_id: Some(cat_id.clone()),
                host_id: "e2e-test-host".to_string(),
                op_type: op_type.to_string(),
                op_group_id: op_group_id.map(str::to_string),
                args_json: args_json.to_string(),
                priority: wing_photovault_db::JobPriority::Normal,
                resume_policy: policy,
                resources: vec![
                    wing_photovault_db::JobResourceSpec {
                        kind: wing_photovault_db::ResourceKind::Catalog,
                        id: "catalog".to_string(),
                        mode: wing_photovault_core::safety_lock::LockMode::Shared,
                    },
                    wing_photovault_db::JobResourceSpec {
                        kind: wing_photovault_db::ResourceKind::Storage,
                        id: "ssd_hot".to_string(),
                        mode: wing_photovault_core::safety_lock::LockMode::Exclusive,
                    },
                ],
            })
            .unwrap();
        let (_att, guard) = jobs_db.start_attempt(&j.job_id, 5555, &lock_dir).unwrap();
        drop(guard);
        j.job_id
    };

    let scan_id = make_dead(
        "scan",
        wing_photovault_db::ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#,
        None,
    );
    let import_id = make_dead(
        "import",
        wing_photovault_db::ResumePolicy::Manual,
        r#"{"schema_version":1,"argv":["import","/tmp/card","--to=ssd_hot"]}"#,
        None,
    );
    let backup_id = make_dead(
        "verify",
        wing_photovault_db::ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["verify","ssd_hot"]}"#,
        Some("grp-backup-rec"),
    );

    // 1. Dry-run must not mutate jobs.db or journal_pending
    let dry = vault.run_json(&["jobs", "--resume-interrupted", "-n"]);
    assert_eq!(dry["dry_run"], true, "dry={dry}");
    assert_eq!(dry["detected_interrupted"], 3, "dry={dry}");
    assert_eq!(dry["recovered_and_queued"], 2, "dry={dry}");
    assert_eq!(dry["blocked"], 1, "dry={dry}");
    assert_eq!(
        jobs_db.get_job(&scan_id).unwrap().unwrap().state,
        wing_photovault_db::JobState::Running
    );
    let cat_ro = wing_photovault_db::Database::open_read_only(&vault.db_path).unwrap();
    assert_eq!(
        cat_ro
            .count_pending_journal_for_group("grp-backup-rec")
            .unwrap(),
        1
    );
    drop(cat_ro);

    // 2. Real execution recovers scan & verify, blocks import, and spawns standalone_dispatcher
    let real = vault.run_json(&["jobs", "--resume-interrupted"]);
    assert_eq!(real["detected_interrupted"], 3, "real={real}");
    assert_eq!(real["recovered_and_queued"], 2, "real={real}");
    assert_eq!(real["blocked"], 1, "real={real}");
    assert_eq!(real["dispatch_mode"], "standalone_dispatcher", "real={real}");

    wait_for_job_completed(&vault, &scan_id, Duration::from_secs(20));
    wait_for_job_completed(&vault, &backup_id, Duration::from_secs(20));
    let import_after = jobs_db.get_job(&import_id).unwrap().unwrap();
    assert_eq!(import_after.state, wing_photovault_db::JobState::Blocked);
    assert_eq!(
        import_after.error_code.as_deref(),
        Some("MANUAL_RESUME_REQUIRED")
    );
}

#[test]
fn daemon_run_resume_interrupted_recovers_and_completes_scan() {
    let vault = TestVault::new("daemon-resume-interrupted");
    vault.write_file("ssd_hot", "2026/IMG_0200.JPG", b"daemon-recovery-0200");

    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = wing_photovault_db::JobsDatabase::open_or_create(&jobs_path).unwrap();
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = wing_photovault_db::Database::open_read_only(&vault.db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    let lock_dir =
        wing_photovault_core::safety_lock::SafetyLockDir::for_catalog_db(&vault.db_path).unwrap();

    let scan = jobs_db
        .create_job(&wing_photovault_db::NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#.to_string(),
            priority: wing_photovault_db::JobPriority::Normal,
            resume_policy: wing_photovault_db::ResumePolicy::Auto,
            resources: vec![
                wing_photovault_db::JobResourceSpec {
                    kind: wing_photovault_db::ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: wing_photovault_core::safety_lock::LockMode::Shared,
                },
                wing_photovault_db::JobResourceSpec {
                    kind: wing_photovault_db::ResourceKind::Storage,
                    id: "ssd_hot".to_string(),
                    mode: wing_photovault_core::safety_lock::LockMode::Exclusive,
                },
            ],
        })
        .unwrap();
    let (_att, guard) = jobs_db.start_attempt(&scan.job_id, 6666, &lock_dir).unwrap();
    drop(guard);

    let mut child = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--format",
            "json",
            "daemon",
            "run",
            "--interval-ms",
            "50",
            "--idle-interval-ms",
            "100",
            "--resume-interrupted",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn daemon with --resume-interrupted");

    wait_for_job_completed(&vault, &scan.job_id, Duration::from_secs(20));
    let _ = vault.run(&["daemon", "stop"]);
    let _ = child.wait();
    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 1, "stats={stats}");
}

#[test]
fn daemon_autostart_dry_run_install_and_uninstall_are_pure() {
    let vault = TestVault::new("daemon-autostart-dry-run");

    let dry_in = vault.run_json(&["daemon", "autostart", "install", "--dry-run"]);
    assert_eq!(dry_in["action"], "install", "dry_in={dry_in}");
    assert_eq!(dry_in["dry_run"], true, "dry_in={dry_in}");
    assert_eq!(dry_in["changed"], false, "dry_in={dry_in}");
    assert!(
        dry_in["entry_id"]
            .as_str()
            .unwrap()
            .starts_with("wingpv-daemon-"),
        "dry_in={dry_in}"
    );
    assert!(
        dry_in["command"]
            .as_str()
            .unwrap()
            .contains("--resume-interrupted"),
        "dry_in={dry_in}"
    );

    let dry_in_no_res = vault.run_json(&[
        "daemon",
        "autostart",
        "install",
        "--dry-run",
        "--no-resume-interrupted",
    ]);
    assert_eq!(dry_in_no_res["dry_run"], true, "dry_in_no_res={dry_in_no_res}");
    assert!(
        !dry_in_no_res["command"]
            .as_str()
            .unwrap()
            .contains("--resume-interrupted"),
        "dry_in_no_res={dry_in_no_res}"
    );

    let dry_un = vault.run_json(&["daemon", "autostart", "uninstall", "--dry-run"]);
    assert_eq!(dry_un["action"], "uninstall", "dry_un={dry_un}");
    assert_eq!(dry_un["dry_run"], true, "dry_un={dry_un}");
    assert_eq!(dry_un["changed"], false, "dry_un={dry_un}");

    // `status` and `uninstall` must work with `--entry-id` even when `--config` does not exist.
    let missing_cfg = vault.root_dir.join("missing-config.toml");
    let custom_id = "wingpv-daemon-0123456789ab";
    let st_out = Command::new(wingpv_bin())
        .args([
            "--config",
            missing_cfg.to_str().unwrap(),
            "--format",
            "json",
            "daemon",
            "autostart",
            "status",
            "--entry-id",
            custom_id,
        ])
        .output()
        .expect("run autostart status with missing config");
    assert!(
        st_out.status.success(),
        "status failed: stderr={}",
        String::from_utf8_lossy(&st_out.stderr)
    );
    let st_json: serde_json::Value = serde_json::from_slice(&st_out.stdout).unwrap();
    assert_eq!(st_json["entry_id"], custom_id);
    assert_eq!(st_json["installed"], false);

    let un_out = Command::new(wingpv_bin())
        .args([
            "--config",
            missing_cfg.to_str().unwrap(),
            "--format",
            "json",
            "daemon",
            "autostart",
            "uninstall",
            "--dry-run",
            "--entry-id",
            custom_id,
        ])
        .output()
        .expect("run autostart uninstall dry-run with missing config");
    assert!(
        un_out.status.success(),
        "uninstall dry-run failed: stderr={}",
        String::from_utf8_lossy(&un_out.stderr)
    );
    let un_json: serde_json::Value = serde_json::from_slice(&un_out.stdout).unwrap();
    assert_eq!(un_json["entry_id"], custom_id);
    assert_eq!(un_json["dry_run"], true);
    assert_eq!(un_json["changed"], false);
}

#[test]
fn scan_and_verify_max_duration_enforces_validation_and_skips_missing_marking() {
    let vault = TestVault::new("max-duration-budget");
    vault.write_file("ssd_hot", "2026/IMG_0001.JPG", b"budget-photo-1");
    vault.run_ok(&["scan", "ssd_hot"]);

    // Invalid specs fail closed immediately.
    let bad_scan = vault.run(&["scan", "ssd_hot", "--max-duration", "0s"]);
    assert!(!bad_scan.status.success());
    let bad_verify = vault.run(&["verify", "ssd_hot", "--max-duration", "bogus"]);
    assert!(!bad_verify.status.success());

    // Delete IMG_0001.JPG from disk and add 40 new files so scan would normally mark IMG_0001 missing
    // if reconciliation ran. With --max-duration 1s and cooldown 2s per file, scan must stop early
    // AND keep IMG_0001.JPG as present (skip missing sweep).
    std::fs::remove_file(vault.ssd_hot.join("2026/IMG_0001.JPG")).unwrap();
    for i in 2..=41 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/IMG_{i:04}.JPG"),
            format!("budget-photo-{i}").as_bytes(),
        );
    }

    let scan_json = vault.run_json(&[
        "scan",
        "ssd_hot",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "2",
        "--max-duration",
        "1s",
    ]);
    assert_eq!(scan_json[0]["files_missing"], 0, "scan_json={scan_json}");
    let stats_after_scan = vault.run_json(&["stats"]);
    let ssd_hot_stats = stats_after_scan["by_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["storage_id"] == "ssd_hot")
        .unwrap();
    assert_eq!(
        ssd_hot_stats["missing_files"], 0,
        "truncated scan must not mark unseen files missing: {stats_after_scan}"
    );

    // Restore IMG_0001.JPG and run verify with --max-duration 3s + cooldown 10s per file.
    // The 3s budget gives busy CI runners ample startup headroom while the 10s cooldown still
    // guarantees truncation right after file 1 without sleeping.
    vault.write_file("ssd_hot", "2026/IMG_0001.JPG", b"budget-photo-1");
    vault.run_ok(&["scan", "ssd_hot"]);
    let verify_json = vault.run_json(&[
        "verify",
        "ssd_hot",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "10",
        "--max-duration",
        "3s",
    ]);
    assert_eq!(
        verify_json[0]["truncated_by_budget"], true,
        "verify_json={verify_json}"
    );
    let checked = verify_json[0]["checked"].as_u64().unwrap();
    assert!(
        (1..41).contains(&checked),
        "expected verify to stop mid-way within budget, got checked={checked}: {verify_json}"
    );
}

#[test]
fn max_duration_u64_max_fails_cleanly_without_registering_jobs() {
    let vault = TestVault::new("max-duration-overflow");
    vault.write_file("ssd_hot", "2026/IMG_0001.JPG", b"overflow-check-1");
    vault.run_ok(&["scan", "ssd_hot"]);

    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    let before_count = wing_photovault_db::JobsDatabase::open_or_create(&jobs_path)
        .unwrap()
        .list_jobs(&wing_photovault_db::JobFilter::default())
        .unwrap()
        .len();

    let bad_scan = vault.run(&["scan", "ssd_hot", "--max-duration", "18446744073709551615"]);
    assert!(!bad_scan.status.success());
    let bad_verify = vault.run(&["verify", "ssd_hot", "--max-duration", "18446744073709551615"]);
    assert!(!bad_verify.status.success());

    let after_count = wing_photovault_db::JobsDatabase::open_or_create(&jobs_path)
        .unwrap()
        .list_jobs(&wing_photovault_db::JobFilter::default())
        .unwrap()
        .len();
    assert_eq!(after_count, before_count, "invalid --max-duration must not register jobs");
}

#[test]
fn verify_preserves_cooldown_interval_when_max_duration_is_set() {
    let vault = TestVault::new("verify-cooldown-interval");
    for i in 1..=80 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/IMG_{i:04}.JPG"),
            format!("cooldown-check-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);

    // With cooldown-every=80 and cooldown-secs=30, verifying 80 files must NOT insert an early
    // cooldown or truncate at chunk size 64.
    let started = Instant::now();
    let verify_json = vault.run_json(&[
        "verify",
        "ssd_hot",
        "--cooldown-every",
        "80",
        "--cooldown-secs",
        "30",
        "--max-duration",
        "10s",
    ]);
    let elapsed = started.elapsed();
    assert_eq!(verify_json[0]["checked"], 80, "verify_json={verify_json}");
    assert_eq!(
        verify_json[0]["truncated_by_budget"], false,
        "verify_json={verify_json}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "verify should not have slept for cooldown; elapsed={elapsed:?}"
    );
}

#[test]
fn verify_multi_storage_short_budget_advances_to_second_storage() {
    let vault = TestVault::new("verify-multi-storage-budget");
    for i in 1..=3 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/HOT_{i:02}.JPG"),
            format!("hot-file-{i}").as_bytes(),
        );
        vault.write_file(
            "hdd_archive",
            &format!("2026/ARC_{i:02}.JPG"),
            format!("arc-file-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);
    vault.run_ok(&["scan", "hdd_archive"]);

    let mut saw_hdd_verified = false;
    for _ in 0..8 {
        let rep = vault.run_json(&[
            "verify",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "2",
            "--max-duration",
            "1s",
        ]);
        if rep
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["storage_id"] == "hdd_archive" && r["checked"].as_u64().unwrap_or(0) > 0)
        {
            saw_hdd_verified = true;
            break;
        }
    }
    assert!(
        saw_hdd_verified,
        "repeated short-budget multi-storage verify runs must advance to hdd_archive"
    );
}

#[test]
fn verify_multi_storage_short_budget_advances_past_modified_files() {
    let vault = TestVault::new("verify-multi-storage-modified");
    vault.write_file("ssd_hot", "a.jpg", b"hot-a-orig");
    vault.write_file("ssd_hot", "b.jpg", b"hot-b-orig");
    vault.write_file("hdd_archive", "a.jpg", b"arc-a-orig");
    vault.write_file("hdd_archive", "b.jpg", b"arc-b-orig");
    vault.run_ok(&["scan", "ssd_hot"]);
    vault.run_ok(&["scan", "hdd_archive"]);

    // Snapshot last_verified_at before verify (scan initializes it on ingest).
    let read_last_verified = || -> std::collections::BTreeMap<(String, String), Option<i64>> {
        let conn = rusqlite::Connection::open_with_flags(
            &vault.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT sc.id, f.rel_path, f.last_verified_at
                 FROM files f
                 JOIN storage_config sc ON sc.storage_key = f.storage_key",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get(2)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let before_verified = read_last_verified();

    // Modify both files on ssd_hot externally with different sizes/contents.
    vault.write_file("ssd_hot", "a.jpg", b"hot-a-modified-longer-content");
    vault.write_file("ssd_hot", "b.jpg", b"hot-b-mod");

    let mut modified_paths = std::collections::BTreeSet::new();
    let mut hdd_ok_count = 0u64;
    for _ in 0..5 {
        let rep = vault.run_json(&[
            "verify",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "30",
            "--max-duration",
            "5s",
        ]);
        for s in rep.as_array().unwrap() {
            if s["storage_id"] == "ssd_hot" {
                for anom in s["anomalies"].as_array().unwrap() {
                    if anom["kind"] == "modified" {
                        modified_paths.insert(anom["rel_path"].as_str().unwrap().to_string());
                    }
                }
            } else if s["storage_id"] == "hdd_archive" {
                hdd_ok_count += s["ok"].as_u64().unwrap_or(0);
            }
        }
    }

    assert!(
        modified_paths.contains("a.jpg") && modified_paths.contains("b.jpg"),
        "expected both modified ssd_hot files to be attempted, got {modified_paths:?}"
    );
    assert!(
        hdd_ok_count >= 2,
        "expected both hdd_archive files to be verified despite modified ssd_hot files, got hdd_ok_count={hdd_ok_count}"
    );

    // Ensure last_verified_at stays unchanged for modified files and advances for verified hdd_archive files.
    let after_verified = read_last_verified();
    for (key, before_ts) in before_verified {
        let after_ts = after_verified.get(&key).copied().flatten();
        if key.0 == "ssd_hot" {
            assert_eq!(
                after_ts, before_ts,
                "modified file {}/{} must keep last_verified_at unchanged",
                key.0, key.1
            );
        } else if key.0 == "hdd_archive" {
            assert!(
                after_ts > before_ts,
                "healthy file {}/{} should have updated last_verified_at (before={before_ts:?}, after={after_ts:?})",
                key.0, key.1
            );
        }
    }
}

#[test]
fn schedule_status_and_tick_dry_run_are_pure_and_do_not_create_jobs_db() {
    let vault = TestVault::new("schedule-pure");
    let toml_append = r#"
[schedule]
enabled = true

[[schedule.tasks]]
id = "hourly-scan"
op = "scan"
every = "1h"
target = "ssd_hot"
"#;
    let mut cfg = fs::read_to_string(&vault.config_path).unwrap();
    cfg.push_str(toml_append);
    fs::write(&vault.config_path, cfg).unwrap();

    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    assert!(!jobs_path.exists());

    let st = vault.run_json(&["schedule", "status"]);
    assert_eq!(st.as_array().unwrap().len(), 1, "st={st}");
    assert_eq!(st[0]["id"], "hourly-scan");
    assert_eq!(st[0]["due"], true);
    assert!(!jobs_path.exists(), "schedule status must not create jobs.db");

    let dry = vault.run_json(&["schedule", "tick", "--dry-run"]);
    assert_eq!(dry["dry_run"], true, "dry={dry}");
    assert_eq!(dry["would_enqueue"], 1, "dry={dry}");
    assert_eq!(dry["enqueued"], 0, "dry={dry}");
    assert_eq!(dry["tasks"][0]["outcome"], "would_enqueue");
    assert!(
        !jobs_path.exists(),
        "schedule tick --dry-run must not create jobs.db"
    );
}

#[test]
fn schedule_tick_enqueues_coalesces_missed_prevents_overlap_and_daemon_dispatches() {
    let vault = TestVault::new("schedule-e2e");
    vault.write_file("ssd_hot", "2026/IMG_0300.JPG", b"sched-photo-0300");

    let toml_append = r#"
[schedule]
enabled = true

[[schedule.tasks]]
id = "frequent-scan"
op = "scan"
every = "10s"
target = "ssd_hot"
"#;
    let mut cfg = fs::read_to_string(&vault.config_path).unwrap();
    cfg.push_str(toml_append);
    fs::write(&vault.config_path, cfg).unwrap();

    // 1. First tick enqueues one job (no_dispatch) and a second immediate tick skips due to overlap.
    let t1 = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t1["enqueued"], 1, "t1={t1}");
    let job_id_1 = t1["tasks"][0]["job_id"].as_str().unwrap().to_string();

    let t2 = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t2["enqueued"], 0, "t2={t2}");
    assert_eq!(t2["tasks"][0]["outcome"], "skipped_active", "t2={t2}");

    // 2. Start daemon: it dispatches job_id_1 and completes it.
    let mut daemon = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--format",
            "json",
            "daemon",
            "run",
            "--interval-ms",
            "50",
            "--idle-interval-ms",
            "100",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon for schedule e2e");

    wait_for_job_completed(&vault, &job_id_1, Duration::from_secs(20));
    let _ = vault.run(&["daemon", "stop"]);
    let _ = daemon.wait();

    // 3. Backdate last_triggered_at by 55s (> 5 intervals) -> tick coalesces missed runs to 1 job.
    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    let backdated = chrono::Utc::now().timestamp_nanos_opt().unwrap() - 55_000_000_000i64;
    {
        let conn = rusqlite::Connection::open(&jobs_path).unwrap();
        conn.execute(
            "UPDATE schedule_runs SET last_triggered_at = ?1 WHERE task_id = 'frequent-scan'",
            rusqlite::params![backdated],
        )
        .unwrap();
    }
    let t3 = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t3["enqueued"], 1, "t3={t3}");
    let missed = t3["tasks"][0]["coalesced_missed"].as_u64().unwrap();
    assert!(missed >= 4, "expected coalesced_missed >= 4, got {t3}");

    // 4. Verify reset works on configured task and rejects unknown task ID.
    let reset_ok = vault.run_json(&["schedule", "reset", "frequent-scan"]);
    assert_eq!(reset_ok["reset"], true, "reset_ok={reset_ok}");
    let reset_bad = vault.run(&["schedule", "reset", "nonexistent-task"]);
    assert!(!reset_bad.status.success());

    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 1, "stats={stats}");
}

#[test]
fn schedule_status_matches_dry_run_and_catalog_failure_does_not_advance_last_triggered() {
    let vault = TestVault::new("schedule-consistency");
    let toml_append = r#"
[schedule]
enabled = true

[[schedule.tasks]]
id = "quick-scan"
op = "scan"
every = "1s"
target = "ssd_hot"
"#;
    let mut cfg = fs::read_to_string(&vault.config_path).unwrap();
    cfg.push_str(toml_append);
    fs::write(&vault.config_path, cfg).unwrap();

    // 1. Enqueue once (no dispatch), wait past `every=1s`, verify status matches dry-run.
    let t1 = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t1["enqueued"], 1, "t1={t1}");
    thread::sleep(Duration::from_millis(1100));
    let st = vault.run_json(&["schedule", "status"]);
    let dry = vault.run_json(&["schedule", "tick", "--dry-run"]);
    assert_eq!(st[0]["time_due"], true, "st={st}");
    assert_eq!(st[0]["eligible"], false, "st={st}");
    assert_eq!(st[0]["due"], false, "st={st}");
    assert_eq!(st[0]["planned_outcome"], "skipped_active", "st={st}");
    assert_eq!(dry["tasks"][0]["outcome"], "skipped_active", "dry={dry}");

    // 2. When catalog DB is missing, tick skips with skipped_catalog_unavailable and does NOT
    //    record last_triggered_at.
    let vault_nocat = TestVault::new("schedule-nocat");
    let mut cfg2 = fs::read_to_string(&vault_nocat.config_path).unwrap();
    cfg2.push_str(toml_append);
    fs::write(&vault_nocat.config_path, cfg2).unwrap();
    fs::remove_file(&vault_nocat.db_path).unwrap();

    let t_nc = vault_nocat.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t_nc["enqueued"], 0, "t_nc={t_nc}");
    assert_eq!(
        t_nc["tasks"][0]["outcome"], "skipped_catalog_unavailable",
        "t_nc={t_nc}"
    );
    let st_nc = vault_nocat.run_json(&["schedule", "status"]);
    assert!(
        st_nc[0]["last_triggered_at"].is_null(),
        "missing catalog must not advance last_triggered_at: {st_nc}"
    );

    // 3. Out-of-range verify --older-than-days fails cleanly without panicking.
    let bad_days = vault.run(&["verify", "ssd_hot", "--older-than-days", "1000000000"]);
    assert!(!bad_days.status.success());
    let stderr = String::from_utf8_lossy(&bad_days.stderr);
    assert!(
        stderr.contains("out of representable range"),
        "expected clean range error, got stderr={stderr}"
    );
}

#[test]
fn schedule_multi_task_catalog_unavailable_enqueues_zero_and_keeps_b_timestamp() {
    let vault = TestVault::new("schedule-multi-nocat");
    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);

    let make_cfg = |a_enabled: bool| {
        format!(
            r#"
[jobs]
max_queued_jobs = 1

[schedule]
enabled = true

[[schedule.tasks]]
id = "task-a"
op = "scan"
enabled = {a_enabled}
every = "1s"
target = "ssd_hot"

[[schedule.tasks]]
id = "task-b"
op = "scan"
enabled = true
every = "1s"
target = "ssd_hot"
"#
        )
    };
    let base_cfg = fs::read_to_string(&vault.config_path).unwrap();

    // 1. Disable A, enqueue and complete B.
    fs::write(&vault.config_path, format!("{base_cfg}\n{}", make_cfg(false))).unwrap();
    let t1 = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t1["enqueued"], 1, "t1={t1}");
    vault.run_ok(&["jobs", "run", "--once"]);
    let st_before = vault.run_json(&["schedule", "status"]);
    let b_last_before = st_before
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "task-b")
        .unwrap()["last_triggered_at"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Enable A, wait > 1s, make catalog unavailable (missing), run tick --no-dispatch.
    fs::write(&vault.config_path, format!("{base_cfg}\n{}", make_cfg(true))).unwrap();
    thread::sleep(Duration::from_millis(1100));
    fs::remove_file(&vault.db_path).unwrap();

    let t2 = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
    assert_eq!(t2["enqueued"], 0, "neither A nor B may enqueue: {t2}");
    let tasks = t2["tasks"].as_array().unwrap();
    let a_res = tasks.iter().find(|t| t["id"] == "task-a").unwrap();
    let b_res = tasks.iter().find(|t| t["id"] == "task-b").unwrap();
    assert_eq!(a_res["outcome"], "skipped_catalog_unavailable", "t2={t2}");
    assert_eq!(b_res["outcome"], "skipped_queue_full", "t2={t2}");

    // Confirm B's last_triggered_at did not advance, outcome WAS reconciled, and 0 queued jobs exist.
    let st_after = vault.run_json(&["schedule", "status"]);
    let b_after = st_after
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "task-b")
        .unwrap();
    assert_eq!(b_after["last_triggered_at"].as_str(), Some(b_last_before.as_str()));
    assert_eq!(b_after["last_outcome"].as_str(), Some("completed"));
    let jobs_db = wing_photovault_db::JobsDatabase::open_read_only(&jobs_path).unwrap();
    let cat_str = canonical_path_str(&vault.db_path);
    assert_eq!(jobs_db.count_queued_jobs(&cat_str, "e2e-test-host").unwrap(), 0);
}

#[test]
fn schedule_queue_slot_fairness_alternates_between_due_tasks() {
    let vault = TestVault::new("schedule-fairness");
    let toml_append = r#"
[jobs]
max_queued_jobs = 1

[schedule]
enabled = true

[[schedule.tasks]]
id = "task-a"
op = "scan"
every = "1s"
target = "ssd_hot"

[[schedule.tasks]]
id = "task-b"
op = "scan"
every = "1s"
target = "ssd_hot"
"#;
    let mut cfg = fs::read_to_string(&vault.config_path).unwrap();
    cfg.push_str(toml_append);
    fs::write(&vault.config_path, cfg).unwrap();

    let mut picked = Vec::new();
    for round in 0..4 {
        let st = vault.run_json(&["schedule", "status"]);
        let dry = vault.run_json(&["schedule", "tick", "--dry-run"]);
        let st_winner = st
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["eligible"] == true)
            .map(|t| t["id"].as_str().unwrap().to_string())
            .expect("one task eligible in status");
        let dry_winner = dry["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["outcome"] == "would_enqueue")
            .map(|t| t["id"].as_str().unwrap().to_string())
            .expect("one task would_enqueue in dry-run");
        assert_eq!(st_winner, dry_winner, "round={round}: status vs dry-run mismatch");

        let tick = vault.run_json(&["schedule", "tick", "--no-dispatch"]);
        assert_eq!(tick["enqueued"], 1, "round={round}: tick={tick}");
        let enqueued_id = tick["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["outcome"] == "enqueued")
            .map(|t| t["id"].as_str().unwrap().to_string())
            .unwrap();
        assert_eq!(enqueued_id, st_winner, "round={round}: tick vs status mismatch");
        picked.push(enqueued_id);

        vault.run_ok(&["jobs", "run", "--once"]);
        if round < 3 {
            thread::sleep(Duration::from_millis(1100));
        }
    }

    assert_eq!(
        picked,
        vec!["task-a", "task-b", "task-a", "task-b"],
        "queue slot must alternate fairly across due tasks"
    );
}

struct DaemonGuard<'a> {
    vault: &'a TestVault,
    child: Option<std::process::Child>,
}

impl<'a> DaemonGuard<'a> {
    fn spawn(vault: &'a TestVault) -> Self {
        let cat_path = canonical_path_str(&vault.db_path);
        let endpoint = IpcEndpoint::for_catalog_path(&cat_path);
        let child = Command::new(wingpv_bin())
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
        Self {
            vault,
            child: Some(child),
        }
    }

    fn stop_cleanly(mut self) {
        let stop = self.vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
        assert_eq!(stop["stopped"], true, "stop={stop}");
        if let Some(mut child) = self.child.take() {
            assert!(child.wait().expect("wait daemon").success());
        }
    }
}

impl Drop for DaemonGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = self.vault.run(&["daemon", "stop", "--timeout-ms", "3000"]);
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

fn wait_for_job_running(vault: &TestVault, job_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let jobs = vault.run_json(&["jobs", "--all", "--limit", "20"]);
        let found = jobs
            .as_array()
            .and_then(|arr| arr.iter().find(|j| j["job_id"] == job_id));
        if let Some(job) = found {
            let state = job["state"].as_str().unwrap_or("");
            if state == "running" {
                return;
            }
            if matches!(state, "failed" | "blocked" | "cancelled") {
                panic!("job '{job_id}' ended in unexpected state '{state}' while waiting for running: {job}");
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job '{job_id}' to reach running (last jobs={jobs})"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn daemon_preempts_long_verify_in_cooldown_for_background_import_and_resumes_verify() {
    let vault = TestVault::new("daemon-preempt-verify-cooldown-import");
    for i in 1..=2 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_05_01/IMG_{i:04}.JPG"),
            format!("verify-payload-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);

    let card_dir = vault.root_dir.join("import_card");
    fs::create_dir_all(card_dir.join("DCIM/100EOSR5")).unwrap();
    fs::write(
        card_dir.join("DCIM/100EOSR5/IMG_9001.JPG"),
        b"imported-photo-9001",
    )
    .unwrap();

    let daemon = DaemonGuard::spawn(&vault);

    let verify_submit = vault.run_json(&[
        "verify",
        "ssd_hot",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "8",
        "-b",
    ]);
    assert_eq!(verify_submit["op_type"], "verify", "submit={verify_submit}");
    let verify_id = verify_submit["job_id"].as_str().expect("verify job_id").to_string();

    wait_for_job_running(&vault, &verify_id, Duration::from_secs(10));
    // Give verify time to complete file 1 and enter the 8s thermal cooldown sleep.
    thread::sleep(Duration::from_millis(400));

    let started = Instant::now();
    let import_submit = vault.run_json(&[
        "import",
        card_dir.to_str().unwrap(),
        "--to",
        "ssd_hot",
        "-b",
    ]);
    assert_eq!(import_submit["op_type"], "import", "submit={import_submit}");
    assert_eq!(import_submit["priority"], "high", "submit={import_submit}");
    let import_id = import_submit["job_id"].as_str().expect("import job_id").to_string();

    wait_for_job_completed(&vault, &import_id, Duration::from_secs(10));
    let import_elapsed = started.elapsed();
    assert!(
        import_elapsed < Duration::from_secs(4),
        "8s verify cooldown should have been interrupted promptly for import (import_elapsed={import_elapsed:?})"
    );

    // Resumed verify finishes the remaining cooldowns (~16s for 3 files with 8s cooldown).
    wait_for_job_completed(&vault, &verify_id, Duration::from_secs(35));

    daemon.stop_cleanly();

    let verify_detail = vault.run_json(&["jobs", "show", &verify_id]);
    assert_eq!(verify_detail["job"]["state"], "completed", "detail={verify_detail}");
    let attempts = verify_detail["attempts"].as_array().expect("attempts");
    assert!(
        attempts.len() >= 2,
        "expected verify to have >= 2 attempts (preempted then resumed): {verify_detail}"
    );

    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 3, "stats={stats}");
}

#[test]
fn daemon_preempts_long_scan_for_background_backup_without_false_missing_and_resumes() {
    let vault = TestVault::new("daemon-preempt-scan-backup");
    for i in 1..=3 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_05_02/INIT_{i:04}.JPG"),
            format!("init-payload-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);

    // Add 3 new files so scan enters 8s cooldown after committing the first new file.
    for i in 1..=3 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_05_02/NEW_{i:04}.JPG"),
            format!("new-payload-{i}").as_bytes(),
        );
    }

    let daemon = DaemonGuard::spawn(&vault);

    let scan_submit = vault.run_json(&[
        "scan",
        "ssd_hot",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "8",
        "-b",
    ]);
    assert_eq!(scan_submit["op_type"], "scan", "submit={scan_submit}");
    let scan_id = scan_submit["job_id"].as_str().expect("scan job_id").to_string();

    wait_for_job_running(&vault, &scan_id, Duration::from_secs(10));
    thread::sleep(Duration::from_millis(400));

    let started = Instant::now();
    let backup_submit = vault.run_json(&["backup", "ssd_hot", "--to", "nas_backup", "-b"]);
    assert_eq!(backup_submit["op_type"], "backup", "submit={backup_submit}");
    assert_eq!(backup_submit["priority"], "normal", "submit={backup_submit}");
    let backup_id = backup_submit["job_id"].as_str().expect("backup job_id").to_string();

    wait_for_job_completed(&vault, &backup_id, Duration::from_secs(10));
    let backup_elapsed = started.elapsed();
    assert!(
        backup_elapsed < Duration::from_secs(4),
        "8s scan cooldown should have been interrupted promptly for backup (backup_elapsed={backup_elapsed:?})"
    );

    // Resumed scan skips already-committed files and finishes the rest.
    wait_for_job_completed(&vault, &scan_id, Duration::from_secs(35));

    daemon.stop_cleanly();

    let scan_detail = vault.run_json(&["jobs", "show", &scan_id]);
    assert_eq!(scan_detail["job"]["state"], "completed", "detail={scan_detail}");
    let attempts = scan_detail["attempts"].as_array().expect("attempts");
    assert!(
        attempts.len() >= 2,
        "expected scan to have >= 2 attempts (preempted then resumed): {scan_detail}"
    );

    let stats = vault.run_json(&["stats"]);
    let ssd_hot_stats = stats["by_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["storage_id"] == "ssd_hot")
        .unwrap();
    assert_eq!(
        ssd_hot_stats["missing_files"], 0,
        "preempted scan must never falsely mark unseen files missing: {stats}"
    );
    assert_eq!(
        ssd_hot_stats["present_files"], 6,
        "resumed scan must index all 6 ssd_hot files: {stats}"
    );
    let nas_stats = stats["by_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["storage_id"] == "nas_backup")
        .unwrap();
    assert!(
        nas_stats["present_files"].as_u64().unwrap_or(0) >= 3,
        "backup must have copied initial files to nas_backup: {stats}"
    );
}

#[test]
fn daemon_runs_verify_and_import_concurrently_on_different_storages_without_preemption() {
    let vault = TestVault::new("daemon-concurrent-different-storages");
    for i in 1..=2 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_05_03/IMG_{i:04}.JPG"),
            format!("hot-payload-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);

    let card_dir = vault.root_dir.join("import_warm_card");
    fs::create_dir_all(card_dir.join("DCIM/100EOSR5")).unwrap();
    fs::write(
        card_dir.join("DCIM/100EOSR5/IMG_9002.JPG"),
        b"imported-warm-photo-9002",
    )
    .unwrap();

    let daemon = DaemonGuard::spawn(&vault);

    let verify_submit = vault.run_json(&[
        "verify",
        "ssd_hot",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "3",
        "-b",
    ]);
    let verify_id = verify_submit["job_id"].as_str().expect("verify job_id").to_string();

    wait_for_job_running(&vault, &verify_id, Duration::from_secs(10));

    let import_submit = vault.run_json(&[
        "import",
        card_dir.to_str().unwrap(),
        "--to",
        "ssd_warm",
        "-b",
    ]);
    let import_id = import_submit["job_id"].as_str().expect("import job_id").to_string();

    wait_for_job_completed(&vault, &import_id, Duration::from_secs(15));
    wait_for_job_completed(&vault, &verify_id, Duration::from_secs(15));

    daemon.stop_cleanly();

    let verify_detail = vault.run_json(&["jobs", "show", &verify_id]);
    assert_eq!(verify_detail["job"]["state"], "completed", "detail={verify_detail}");
    let verify_attempts = verify_detail["attempts"].as_array().expect("attempts");
    assert_eq!(
        verify_attempts.len(),
        1,
        "verify on ssd_hot must not be preempted by import on separate ssd_warm: {verify_detail}"
    );
    let import_detail = vault.run_json(&["jobs", "show", &import_id]);
    assert_eq!(import_detail["job"]["state"], "completed", "detail={import_detail}");
    let import_attempts = import_detail["attempts"].as_array().expect("import attempts");
    assert_eq!(import_attempts.len(), 1, "import detail={import_detail}");

    let v_start = verify_attempts[0]["started_at"].as_i64().expect("verify started_at");
    let v_end = verify_attempts[0]["finished_at"].as_i64().expect("verify finished_at");
    let i_start = import_attempts[0]["started_at"].as_i64().expect("import started_at");
    let i_end = import_attempts[0]["finished_at"].as_i64().expect("import finished_at");
    assert!(
        i_start < v_end && v_start < i_end,
        "verify [{v_start}, {v_end}] and import [{i_start}, {i_end}] must overlap in execution time"
    );

    let stats = vault.run_json(&["stats"]);
    assert_eq!(stats["total_present_files"], 3, "stats={stats}");
}

#[test]
fn unchanged_scan_after_manifest_import_honors_pause_and_resumes_same_job_id() {
    let vault = TestVault::new("unchanged-scan-pause");
    for i in 0..6 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/IMG_{i:04}.JPG"),
            format!("unchanged-photo-{i:04}").as_bytes(),
        );
    }

    // Seed a fresh catalog via manifest export -> import so all 6 files are registered as
    // present with matching (byte_size, mtime_ns) and 0 `scan_identity` cache rows, matching
    // the `remote-scan` -> local SMB `scan` condition from Issue #209.
    vault.run_ok(&["scan", "ssd_hot"]);
    let seed_jsonl = vault.root_dir.join("seed.jsonl");
    let seed_str = seed_jsonl.to_string_lossy().into_owned();
    vault.run_ok_text(&["manifest", "export", "ssd_hot", &seed_str]);

    let jobs_path = wing_photovault_db::JobsDatabase::default_path_for_catalog(&vault.db_path);
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", vault.db_path.display()));
        let _ = fs::remove_file(format!("{}{suffix}", jobs_path.display()));
    }
    vault.run_ok(&["db", "init"]);
    vault.run_ok(&["manifest", "import", &seed_str, "--storage", "ssd_hot"]);

    let mut child = Command::new(wingpv_bin())
        .args([
            "--mini-ui-protocol=2",
            "--config",
            vault.config_path.to_str().unwrap(),
            "--format",
            "json",
            "-f",
            "scan",
            "ssd_hot",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn foreground unchanged scan");

    let stderr = child.stderr.take().expect("stderr pipe");
    let (tx, rx) = std::sync::mpsc::channel();
    let stderr_thread = thread::spawn(move || {
        use std::io::BufRead;
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(id) = line.strip_prefix("WINGPV_MINI_UI_JOB_ID=") {
                let _ = tx.send(id.trim().to_string());
            }
        }
    });

    let job_id = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("receive WINGPV_MINI_UI_JOB_ID marker from unchanged scan");

    let pause_out = vault.run(&["jobs", "pause", &job_id]);
    assert!(
        pause_out.status.success(),
        "pause stderr={}",
        String::from_utf8_lossy(&pause_out.stderr)
    );
    let _ = stderr_thread.join();

    let out = child.wait_with_output().expect("wait paused unchanged scan");
    assert!(
        out.status.success(),
        "paused unchanged scan failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let show_paused = vault.run_json(&["jobs", "show", &job_id]);
    assert_eq!(show_paused["job"]["state"], "paused", "show={show_paused}");
    assert_eq!(
        show_paused["job"]["pause_reason"], "user",
        "show={show_paused}"
    );
    assert_eq!(
        show_paused["job"]["resumable"], true,
        "show={show_paused}"
    );

    let stats_paused = vault.run_json(&["stats"]);
    assert_eq!(stats_paused["total_present_files"], 6, "stats={stats_paused}");
    let hot_paused = stats_paused["by_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["storage_id"] == "ssd_hot")
        .unwrap();
    assert_eq!(hot_paused["missing_files"], 0, "stats={stats_paused}");

    let resume_json = vault.run_json(&["jobs", "resume", &job_id]);
    assert_eq!(resume_json["state"], "queued", "resume={resume_json}");
    assert_eq!(
        resume_json["dispatch_mode"], "standalone_worker",
        "resume={resume_json}"
    );

    wait_for_job_completed(&vault, &job_id, Duration::from_secs(30));

    let show_done = vault.run_json(&["jobs", "show", &job_id]);
    assert_eq!(show_done["job"]["state"], "completed", "show={show_done}");
    assert_eq!(show_done["job"]["progress_done"], 6, "show={show_done}");

    let stats_done = vault.run_json(&["stats"]);
    assert_eq!(stats_done["total_present_files"], 6, "stats={stats_done}");
    let hot_done = stats_done["by_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["storage_id"] == "ssd_hot")
        .unwrap();
    assert_eq!(hot_done["missing_files"], 0, "stats={stats_done}");
}
