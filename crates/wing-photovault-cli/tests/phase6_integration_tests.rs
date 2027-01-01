mod common;

use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{wingpv_bin, TestVault};
use wing_photovault_core::ipc::{
    read_bounded_line, write_json_line, DaemonEvent, DaemonRequest, DaemonResponse, IpcEndpoint,
    IpcStream, MAX_IPC_LINE_BYTES,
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

struct DaemonGuard<'a> {
    vault: &'a TestVault,
    endpoint: IpcEndpoint,
    child: Option<Child>,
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
            endpoint,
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

fn wait_for_job_state(vault: &TestVault, job_id: &str, wanted: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let jobs = vault.run_json(&["jobs", "--all", "--limit", "30"]);
        if let Some(job) = jobs
            .as_array()
            .and_then(|arr| arr.iter().find(|j| j["job_id"] == job_id))
        {
            let state = job["state"].as_str().unwrap_or("");
            if state == wanted {
                return;
            }
            if wanted == "completed" && matches!(state, "failed" | "blocked" | "cancelled") {
                panic!("job '{job_id}' ended in unexpected state '{state}': {job}");
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for job '{job_id}' to reach '{wanted}' (last jobs={jobs})"
        );
        thread::sleep(Duration::from_millis(40));
    }
}

fn storage_stats<'a>(stats: &'a serde_json::Value, storage_id: &str) -> &'a serde_json::Value {
    stats["by_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["storage_id"] == storage_id)
        .unwrap_or_else(|| panic!("storage '{storage_id}' not found in stats={stats}"))
}

#[test]
fn phase6_8_force_kill_mid_scan_recovers_cleanly_without_false_missing() {
    let vault = TestVault::new("p6-8-force-kill-scan");
    for i in 1..=5 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_08_01/INIT_{i:04}.JPG"),
            format!("init-photo-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);

    // Add 3 new files so the scan commits file 1 and pauses in a 3s cooldown.
    for i in 1..=3 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_08_01/NEW_{i:04}.JPG"),
            format!("new-photo-{i}").as_bytes(),
        );
    }

    let mut worker = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--lang",
            "en",
            "--no-pager",
            "--no-color",
            "scan",
            "ssd_hot",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "3",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn foreground scan worker");

    let deadline = Instant::now() + Duration::from_secs(10);
    let running_job_id = loop {
        let jobs = vault.run_json(&["jobs", "--limit", "10"]);
        if let Some(id) = jobs.as_array().and_then(|arr| {
            arr.iter()
                .find(|j| j["op_type"] == "scan" && j["state"] == "running")
                .and_then(|j| j["job_id"].as_str().map(str::to_string))
        }) {
            break id;
        }
        assert!(Instant::now() < deadline, "scan job never reached running: {jobs}");
        thread::sleep(Duration::from_millis(30));
    };

    // Wait briefly so the worker enters cooldown, then hard-kill it.
    thread::sleep(Duration::from_millis(350));
    worker.kill().expect("kill scan worker");
    let _ = worker.wait();

    // Detect interrupted job cleanly; never mark unseen files missing.
    let detect = vault.run_json(&["jobs", "--detect-interrupted"]);
    let found_interrupted = detect
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job_id"] == running_job_id)
        .expect("killed scan must be reported");
    assert_eq!(
        found_interrupted["state"], "interrupted",
        "detect={detect}"
    );
    let stats_mid = vault.run_json(&["stats"]);
    assert_eq!(
        storage_stats(&stats_mid, "ssd_hot")["missing_files"],
        0,
        "force-killed scan must not falsely mark files missing: {stats_mid}"
    );

    // Dry-run recovery must be pure.
    let dry = vault.run_json(&["jobs", "--resume-interrupted", "--dry-run"]);
    assert!(
        dry["recovered_and_queued"].as_u64().unwrap_or(0) >= 1,
        "dry={dry}"
    );
    let after_dry = vault.run_json(&["jobs", "show", &running_job_id]);
    assert_eq!(after_dry["job"]["state"], "interrupted", "after_dry={after_dry}");

    // Real recovery re-queues and completes the scan cleanly.
    let resume = vault.run_json(&["jobs", "--resume-interrupted"]);
    assert!(
        resume["recovered_and_queued"].as_u64().unwrap_or(0) >= 1,
        "resume={resume}"
    );
    wait_for_job_state(&vault, &running_job_id, "completed", Duration::from_secs(25));

    let stats_final = vault.run_json(&["stats"]);
    let hot = storage_stats(&stats_final, "ssd_hot");
    assert_eq!(hot["present_files"], 8, "stats_final={stats_final}");
    assert_eq!(hot["missing_files"], 0, "stats_final={stats_final}");
}

#[test]
fn phase6_8_storage_disconnect_blocks_fail_closed_and_never_marks_missing() {
    let vault = TestVault::new("p6-8-storage-disconnect");
    for i in 1..=4 {
        vault.write_file(
            "hdd_archive",
            &format!("2026/2026_08_02/ARC_{i:04}.JPG"),
            format!("archive-photo-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "hdd_archive"]);

    // Simulate physical disconnect by moving storage root away.
    let offline_dir = vault.root_dir.join("hdd_archive_offline");
    fs::rename(&vault.hdd_archive, &offline_dir).expect("disconnect hdd_archive");

    // Direct verify/scan must preserve all 4 files as present (offline != missing).
    let _ = vault.run(&["verify", "hdd_archive"]);
    let _ = vault.run(&["scan", "hdd_archive"]);
    let stats_offline = vault.run_json(&["stats"]);
    let arc_off = storage_stats(&stats_offline, "hdd_archive");
    assert_eq!(arc_off["present_files"], 4, "stats={stats_offline}");
    assert_eq!(arc_off["missing_files"], 0, "stats={stats_offline}");

    // Background scan via daemon must transition Fail Closed to `blocked`.
    let daemon = DaemonGuard::spawn(&vault);
    let submit = vault.run_json(&["scan", "hdd_archive", "-b"]);
    let job_id = submit["job_id"].as_str().unwrap().to_string();
    wait_for_job_state(&vault, &job_id, "blocked", Duration::from_secs(10));

    let stats_blocked = vault.run_json(&["stats"]);
    let arc_blk = storage_stats(&stats_blocked, "hdd_archive");
    assert_eq!(arc_blk["present_files"], 4, "stats={stats_blocked}");
    assert_eq!(arc_blk["missing_files"], 0, "stats={stats_blocked}");

    // Reconnect storage and resume the blocked job to completion.
    fs::rename(&offline_dir, &vault.hdd_archive).expect("reconnect hdd_archive");
    let resume = vault.run_json(&["jobs", "resume", &job_id]);
    assert_eq!(resume["state"], "queued", "resume={resume}");
    wait_for_job_state(&vault, &job_id, "completed", Duration::from_secs(15));

    daemon.stop_cleanly();

    let stats_final = vault.run_json(&["stats"]);
    let arc_fin = storage_stats(&stats_final, "hdd_archive");
    assert_eq!(arc_fin["present_files"], 4, "stats={stats_final}");
    assert_eq!(arc_fin["missing_files"], 0, "stats={stats_final}");
}

#[test]
fn phase6_8_catalog_restore_blocks_stale_paused_job_resume_fail_closed() {
    let vault = TestVault::new("p6-8-catalog-swap");
    for i in 1..=6 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_08_03/IMG_{i:04}.JPG"),
            format!("swap-photo-{i}").as_bytes(),
        );
    }

    let mut worker = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--lang",
            "en",
            "--no-pager",
            "--no-color",
            "scan",
            "ssd_hot",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "8",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scan worker");

    let deadline = Instant::now() + Duration::from_secs(10);
    let job_id = loop {
        let jobs = vault.run_json(&["jobs", "--limit", "10"]);
        if let Some(id) = jobs.as_array().and_then(|arr| {
            arr.iter()
                .find(|j| j["op_type"] == "scan" && j["state"] == "running")
                .and_then(|j| j["job_id"].as_str().map(str::to_string))
        }) {
            break id;
        }
        assert!(Instant::now() < deadline, "scan never reached running: {jobs}");
        thread::sleep(Duration::from_millis(30));
    };

    vault.run_ok(&["jobs", "pause", &job_id]);
    assert!(worker.wait().expect("wait paused worker").success());
    let paused = vault.run_json(&["jobs", "show", &job_id]);
    assert_eq!(paused["job"]["state"], "paused", "paused={paused}");

    // Simulate restoring a different catalog DB at the same path (fresh catalog_id).
    let alt_db = vault.root_dir.join("restored_catalog.db");
    let _ = wing_photovault_db::Database::create_new(&alt_db).expect("create restored catalog");
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{}{suffix}", vault.db_path.display());
        let _ = fs::remove_file(p);
    }
    fs::rename(&alt_db, &vault.db_path).expect("swap catalog db");

    // Resuming the stale paused job against a mismatched catalog_id must fail closed.
    let resume_out = vault.run(&["jobs", "resume", &job_id]);
    assert!(
        !resume_out.status.success(),
        "resume must fail closed after catalog swap (stdout={}, stderr={})",
        String::from_utf8_lossy(&resume_out.stdout),
        String::from_utf8_lossy(&resume_out.stderr)
    );
}

#[test]
fn phase6_8_ipc_client_disconnect_and_reconnect_does_not_affect_running_job() {
    let vault = TestVault::new("p6-8-ipc-reconnect");
    for i in 1..=3 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_08_04/IMG_{i:04}.JPG"),
            format!("ipc-photo-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "ssd_hot"]);

    let daemon = DaemonGuard::spawn(&vault);
    let submit = vault.run_json(&[
        "verify",
        "ssd_hot",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "2",
        "-b",
    ]);
    let job_id = submit["job_id"].as_str().unwrap().to_string();
    wait_for_job_state(&vault, &job_id, "running", Duration::from_secs(10));

    // Client 1 subscribes, reads initial snapshot confirming active job, then abruptly drops.
    {
        let mut s1 = IpcStream::connect(&daemon.endpoint).expect("connect ipc client 1");
        write_json_line(&mut s1, &DaemonRequest::Subscribe).expect("subscribe 1");
        let mut r1 = BufReader::new(s1);
        let mut saw_job = false;
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if let Some(line) = read_bounded_line(&mut r1, MAX_IPC_LINE_BYTES).expect("read s1") {
                let ev: DaemonEvent = serde_json::from_str(&line).expect("parse s1 event");
                if let DaemonEvent::Snapshot { jobs, done, .. } = ev {
                    if jobs.iter().any(|j| j.job_id == job_id) {
                        saw_job = true;
                    }
                    if done {
                        break;
                    }
                }
            }
        }
        assert!(saw_job, "client 1 snapshot must include running job '{job_id}'");
    }

    // Client 2 reconnects and observes snapshot/upsert until the job completes unaffected.
    {
        let mut s2 = IpcStream::connect(&daemon.endpoint).expect("connect ipc client 2");
        write_json_line(&mut s2, &DaemonRequest::Subscribe).expect("subscribe 2");
        let mut r2 = BufReader::new(s2);
        let mut saw_completed = false;
        let dl = Instant::now() + Duration::from_secs(15);
        while Instant::now() < dl {
            if let Some(line) = read_bounded_line(&mut r2, MAX_IPC_LINE_BYTES).expect("read s2") {
                let ev: DaemonEvent = serde_json::from_str(&line).expect("parse s2 event");
                match ev {
                    DaemonEvent::Snapshot { jobs, .. } => {
                        if jobs
                            .iter()
                            .any(|j| j.job_id == job_id && j.state == "completed")
                        {
                            saw_completed = true;
                            break;
                        }
                    }
                    DaemonEvent::Upsert { job, .. }
                        if job.job_id == job_id && job.state == "completed" =>
                    {
                        saw_completed = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_completed,
            "reconnected client 2 must observe job '{job_id}' reaching completed"
        );
    }

    daemon.stop_cleanly();

    let detail = vault.run_json(&["jobs", "show", &job_id]);
    assert_eq!(detail["job"]["state"], "completed", "detail={detail}");
    assert_eq!(
        detail["attempts"].as_array().unwrap().len(),
        1,
        "GUI disconnect/reconnect must not restart running job: {detail}"
    );
}

#[test]
fn phase6_8_find_and_stats_stay_responsive_while_background_job_runs() {
    let vault = TestVault::new("p6-8-concurrent-reads");
    for i in 1..=20 {
        vault.write_file(
            "hdd_archive",
            &format!("2026/2026_08_05/HDD_{i:04}.JPG"),
            format!("hdd-photo-{i}").as_bytes(),
        );
    }
    for i in 1..=10 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_08_05/SSD_{i:04}.JPG"),
            format!("ssd-photo-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "hdd_archive"]);
    vault.run_ok(&["scan", "ssd_hot"]);

    let daemon = DaemonGuard::spawn(&vault);
    let submit = vault.run_json(&[
        "verify",
        "hdd_archive",
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "2",
        "-b",
    ]);
    let job_id = submit["job_id"].as_str().unwrap().to_string();
    wait_for_job_state(&vault, &job_id, "running", Duration::from_secs(10));

    // Read operations must remain unobstructed while background verify runs.
    for round in 0..5 {
        let find_out = vault.run_json(&["find"]);
        assert!(find_out.is_object() || find_out.is_array(), "round={round} find={find_out}");
        let stats_out = vault.run_json(&["stats"]);
        assert_eq!(
            stats_out["total_present_files"], 30,
            "round={round} stats={stats_out}"
        );
    }

    // Cancel verify cleanly so the test finishes quickly.
    vault.run_ok(&["jobs", "cancel", &job_id]);
    wait_for_job_state(&vault, &job_id, "cancelled", Duration::from_secs(10));
    daemon.stop_cleanly();
}
