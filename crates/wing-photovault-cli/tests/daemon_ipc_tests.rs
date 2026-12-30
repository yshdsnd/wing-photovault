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
            chunk_index: 0,
            chunk_count: 1,
            done: true,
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

#[test]
fn daemon_stop_does_not_dispatch_newly_queued_job() {
    let vault = TestVault::new("daemon-stop-no-dispatch");
    vault.write_file("ssd_hot", "2026/2026_08_01/IMG_0001.JPG", b"stop-test");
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

    // Stop WITHOUT Wake: daemon must exit cleanly WITHOUT dispatching `queued`.
    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true, "stop={stop}");
    assert!(daemon.wait().expect("wait daemon").success());

    let after = jobs_db.get_job(&queued.job_id).unwrap().unwrap();
    assert_eq!(
        after.state,
        JobState::Queued,
        "queued job must not be dispatched during daemon stop"
    );
}

#[test]
fn daemon_evicts_disconnected_subscriber_while_idle() {
    let vault = TestVault::new("daemon-evict-subscriber");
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

    let _ = wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    // Subscribe, read initial snapshot, then drop connection abruptly.
    {
        let mut sub = IpcStream::connect(&endpoint).expect("connect subscriber");
        write_json_line(&mut sub, &DaemonRequest::Subscribe).expect("send subscribe");
        let mut reader = BufReader::new(sub);
        let _ = read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES)
            .expect("read snapshot")
            .expect("snapshot line");
    }

    // Heartbeat + SubscriberGuard must evict the closed subscriber promptly while idle.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut cleared = false;
    while Instant::now() < deadline {
        let st = vault.run_json(&["daemon", "status"]);
        if st["status"]["subscribers"].as_u64() == Some(0) {
            cleared = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(cleared, "disconnected subscriber must be evicted while idle");

    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true);
    assert!(daemon.wait().expect("wait daemon").success());
}

#[test]
fn daemon_snapshot_and_subscribe_handle_100_jobs_with_long_messages_within_frame_limit() {
    let vault = TestVault::new("daemon-chunked-snapshot");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&cat_path);

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let long_msg = "m".repeat(400);

    // Seed 100 jobs for the current host (with 400-byte messages) + 5 newer jobs for another host.
    for _ in 0..100 {
        let j = jobs_db
            .create_job(&NewJobInput {
                catalog_path: cat_path.clone(),
                catalog_id: Some(cat_id.clone()),
                host_id: "e2e-test-host".to_string(),
                op_type: "scan".to_string(),
                op_group_id: None,
                args_json: r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#.to_string(),
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Auto,
                resources: vec![],
            })
            .unwrap();
        jobs_db
            .transition_state(&j.job_id, JobState::Blocked, None, Some(&long_msg), Some("TEST"))
            .unwrap();
    }
    for _ in 0..5 {
        jobs_db
            .create_job(&NewJobInput {
                catalog_path: cat_path.clone(),
                catalog_id: Some(cat_id.clone()),
                host_id: "other-host".to_string(),
                op_type: "scan".to_string(),
                op_group_id: None,
                args_json: r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#.to_string(),
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Auto,
                resources: vec![],
            })
            .unwrap();
    }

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
            "2000",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon run");

    let _ = wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    // 1. Single-frame Snapshot RPC fits within 64 KiB and marks truncation honestly if needed.
    let mut snap_stream = IpcStream::connect(&endpoint).expect("connect snapshot");
    write_json_line(&mut snap_stream, &DaemonRequest::Snapshot).expect("send snapshot");
    let mut snap_reader = BufReader::new(snap_stream);
    let snap_line = read_bounded_line(&mut snap_reader, MAX_IPC_LINE_BYTES)
        .expect("read snapshot resp")
        .expect("non-eof");
    assert!(snap_line.len() < MAX_IPC_LINE_BYTES);
    let snap_resp: DaemonResponse = serde_json::from_str(&snap_line).expect("parse snapshot resp");
    assert!(snap_resp.ok, "snapshot resp={snap_resp:?}");
    let returned = snap_resp.jobs.unwrap().len();
    assert!(returned > 0 && returned <= 100);
    if returned < 100 {
        assert!(snap_resp.truncated);
        assert_eq!(snap_resp.total_jobs, Some(100));
    }

    // 2. Subscribe receives ALL 100 current-host jobs across valid <= 64 KiB snapshot chunks.
    let mut sub_stream = IpcStream::connect(&endpoint).expect("connect subscriber");
    write_json_line(&mut sub_stream, &DaemonRequest::Subscribe).expect("send subscribe");
    let mut sub_reader = BufReader::new(sub_stream);
    let mut received = 0usize;
    let mut chunks_seen = 0usize;
    loop {
        let line = read_bounded_line(&mut sub_reader, MAX_IPC_LINE_BYTES)
            .expect("read snapshot chunk")
            .expect("non-eof");
        assert!(line.len() < MAX_IPC_LINE_BYTES);
        let evt: DaemonEvent = serde_json::from_str(&line).expect("parse snapshot chunk");
        match evt {
            DaemonEvent::Snapshot {
                chunk_index,
                done,
                jobs,
                ..
            } => {
                assert_eq!(chunk_index, chunks_seen);
                chunks_seen += 1;
                received += jobs.len();
                if done {
                    break;
                }
            }
            other => panic!("expected Snapshot chunk, got {other:?}"),
        }
    }
    assert_eq!(received, 100, "all 100 current-host jobs must be delivered");

    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true);
    assert!(daemon.wait().expect("wait daemon").success());
}

#[test]
fn daemon_stalled_ipc_client_does_not_block_status_or_stop() {
    let vault = TestVault::new("daemon-stalled-client");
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
            "500",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon run");

    let _ = wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    // Open a stalled IPC client that never sends any request bytes.
    let _stalled = IpcStream::connect(&endpoint).expect("connect stalled client");

    let status = vault.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], true, "status={status}");

    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true, "stop={stop}");
    assert!(daemon.wait().expect("wait daemon").success());
}

#[test]
fn daemon_connection_limit_rejects_without_blocking_accept_thread_and_recovers() {
    let vault = TestVault::new("daemon-conn-limit");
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
            "500",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon run");

    let _ = wait_for_daemon_ready(&endpoint, Duration::from_secs(10));

    // Occupy all 64 IPC connection slots with silent, unread clients.
    let mut held_clients = Vec::with_capacity(64);
    for i in 0..64 {
        let client = IpcStream::connect(&endpoint)
            .unwrap_or_else(|e| panic!("connect held client {i}: {e}"));
        held_clients.push(client);
    }
    thread::sleep(Duration::from_millis(150));

    // Connect an unread 65th client; accept thread must not block waiting for it to read.
    let _unread_rejected = IpcStream::connect(&endpoint).expect("connect 65th unread client");
    thread::sleep(Duration::from_millis(50));

    // A 66th client must also be rejected/closed promptly, proving accept_thread stayed live.
    let start = Instant::now();
    let extra = IpcStream::connect(&endpoint).expect("connect 66th client");
    let mut reader = BufReader::new(extra);
    match read_bounded_line(&mut reader, MAX_IPC_LINE_BYTES) {
        Ok(Some(line)) => {
            let resp: DaemonResponse = serde_json::from_str(&line).expect("parse reject resp");
            assert!(!resp.ok, "expected rejection when limit reached: {resp:?}");
        }
        Ok(None) | Err(_) => {
            // Immediate non-blocking drop/close is also acceptable under limit saturation.
        }
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "rejecting extra client blocked accept thread: {elapsed:?}"
    );

    // Release the 64 held clients and poll until silent connections expire and slots recover
    // (on Windows PIPE_NOWAIT, silent closed handles time out at IPC_READ_TIMEOUT = 5s).
    drop(_unread_rejected);
    drop(held_clients);
    let recovery_deadline = Instant::now() + Duration::from_secs(8);
    let mut recovered = false;
    while Instant::now() < recovery_deadline {
        let status = vault.run_json(&["daemon", "status"]);
        if status["running"] == true {
            recovered = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(recovered, "daemon status did not recover after releasing 64 held clients");

    let stop = vault.run_json(&["daemon", "stop", "--timeout-ms", "5000"]);
    assert_eq!(stop["stopped"], true, "stop={stop}");
    assert!(daemon.wait().expect("wait daemon").success());
}
