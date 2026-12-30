mod common;

use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::{wingpv_bin, TestVault};
use wing_photovault_core::ipc::{
    read_bounded_line, write_json_line, DaemonEvent, DaemonRequest, DaemonResponse, IpcEndpoint,
    IpcStream, IPC_PROTOCOL_VERSION, MAX_IPC_LINE_BYTES,
};
use wing_photovault_core::safety_lock::LockMode;
use wing_photovault_db::{
    Database, JobPriority, JobResourceSpec, JobState, JobsDatabase, NewJobInput, ResourceKind,
    ResumePolicy,
};

fn canonical_path_str(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn catalog_id_for(db_path: &Path) -> String {
    let db = Database::open_read_only(db_path).expect("open catalog read-only");
    db.catalog_id()
        .expect("read catalog_id")
        .expect("catalog_id must be present")
}

fn wait_for_daemon_ready(endpoint: &IpcEndpoint, timeout: Duration) -> DaemonResponse {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(mut stream) = IpcStream::connect(endpoint) {
            if write_json_line(&mut stream, &DaemonRequest::Status).is_ok() {
                let mut reader = BufReader::new(stream);
                if let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES) {
                    if let Ok(resp) = serde_json::from_str::<DaemonResponse>(&line) {
                        if resp.ok {
                            return resp;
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

#[test]
fn daemon_single_instance_guard_status_and_graceful_stop() {
    let vault = TestVault::new("daemon-single-instance");
    let cat_path = canonical_path_str(&vault.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&cat_path);

    // Before start, status reports running=false cleanly.
    let before = vault.run_json(&["daemon", "status"]);
    assert_eq!(before["running"], false);

    // Start resident daemon.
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
            "200",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon run");

    let ready = wait_for_daemon_ready(&endpoint, Duration::from_secs(10));
    assert_eq!(ready.protocol_version, IPC_PROTOCOL_VERSION);

    let status = vault.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], true, "status={status}");
    assert_eq!(status["status"]["pid"], daemon.id());
    assert_eq!(status["status"]["idle"], true);

    // Second daemon instance for the same catalog MUST fail closed immediately.
    let dup = vault.run(&["daemon", "run"]);
    assert!(
        !dup.status.success(),
        "second daemon instance must fail single-instance guard"
    );

    // Graceful stop via Local IPC.
    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true, "stop={stop}");
    assert_eq!(stop["already_stopped"], false, "stop={stop}");

    let exit = daemon.wait().expect("wait daemon");
    assert!(exit.success(), "daemon should exit 0 on graceful stop");

    let after = vault.run_json(&["daemon", "status"]);
    assert_eq!(after["running"], false);
    assert_eq!(after["lock_held"], false);
}

#[test]
fn daemon_ipc_subscribe_streams_snapshot_and_live_job_deltas() {
    let vault = TestVault::new("daemon-ipc-subscribe");
    vault.write_file("ssd_hot", "2026/2026_07_01/IMG_0001.JPG", b"daemon-hot-1");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);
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

    let _ = wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    // Subscribe over Local IPC and read initial Snapshot.
    let mut sub_stream = IpcStream::connect(&endpoint).expect("connect subscriber");
    write_json_line(&mut sub_stream, &DaemonRequest::Subscribe).expect("send subscribe");
    let mut sub_reader = BufReader::new(sub_stream);
    let init_line = read_bounded_line(&mut sub_reader, MAX_IPC_LINE_BYTES)
        .expect("read snapshot")
        .expect("snapshot line");
    let init_evt: DaemonEvent = serde_json::from_str(&init_line).expect("parse snapshot");
    assert!(matches!(
        init_evt,
        DaemonEvent::Snapshot {
            protocol_version: IPC_PROTOCOL_VERSION,
            jobs,
            ..
        } if jobs.is_empty()
    ));

    // Enqueue a scan job while daemon is in long idle wait (5000ms), then send Wake.
    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    let queued = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: serde_json::json!({
                "schema_version": 1,
                "argv": ["scan", "ssd_hot"],
            })
            .to_string(),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                JobResourceSpec {
                    kind: ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: LockMode::Shared,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: "ssd_hot".to_string(),
                    mode: LockMode::Exclusive,
                },
            ],
        })
        .expect("create queued job");

    let mut wake_stream = IpcStream::connect(&endpoint).expect("connect wake");
    write_json_line(&mut wake_stream, &DaemonRequest::Wake).expect("send wake");
    drop(wake_stream);

    // Wait for Upsert delta confirming the daemon picked up and completed the job.
    let mut saw_completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_completed {
        let line = read_bounded_line(&mut sub_reader, MAX_IPC_LINE_BYTES)
            .expect("read delta")
            .expect("delta line");
        let evt: DaemonEvent = serde_json::from_str(&line).expect("parse delta");
        if let DaemonEvent::Upsert { job, .. } = evt {
            if job.job_id == queued.job_id && job.state == "completed" {
                saw_completed = true;
            }
        }
    }
    assert!(
        saw_completed,
        "subscriber must receive Upsert completed delta for {}",
        queued.job_id
    );
    assert_eq!(
        jobs_db.get_job(&queued.job_id).unwrap().unwrap().state,
        JobState::Completed
    );

    // Request shutdown and verify subscriber receives Shutdown event cleanly.
    let mut stop_stream = IpcStream::connect(&endpoint).expect("connect stop");
    write_json_line(&mut stop_stream, &DaemonRequest::Shutdown).expect("send shutdown");
    drop(stop_stream);

    let mut saw_shutdown = false;
    while let Some(line) = read_bounded_line(&mut sub_reader, MAX_IPC_LINE_BYTES).expect("read") {
        let evt: DaemonEvent = serde_json::from_str(&line).expect("parse");
        if matches!(evt, DaemonEvent::Shutdown { .. }) {
            saw_shutdown = true;
            break;
        }
    }
    assert!(saw_shutdown, "subscriber must receive Shutdown event");
    assert!(daemon.wait().expect("wait daemon").success());
}

#[test]
fn daemon_idle_exit_secs_exits_cleanly_when_idle() {
    let vault = TestVault::new("daemon-idle-exit");
    let started = Instant::now();
    let out = vault.run_json(&[
        "daemon",
        "run",
        "--interval-ms",
        "100",
        "--idle-interval-ms",
        "100",
        "--idle-exit-secs",
        "1",
    ]);
    assert_eq!(out["dispatched"], 0, "out={out}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "daemon idle-exit should exit promptly, elapsed={:?}",
        started.elapsed()
    );
}
