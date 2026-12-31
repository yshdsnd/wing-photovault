use std::collections::HashMap;
use std::path::Path;

use wing_photovault_core::ipc::{DaemonEvent, DaemonJobSummary};

use super::*;

fn sample_job(id: &str, state: &str) -> DaemonJobSummary {
    DaemonJobSummary {
        job_id: id.to_string(),
        op_type: "backup".to_string(),
        state: state.to_string(),
        pause_reason: None,
        priority: "high".to_string(),
        phase: Some("copy".to_string()),
        progress_done: 5,
        progress_total: Some(10),
        progress_unit: Some("files".to_string()),
        bytes_done: 500,
        bytes_total: Some(1000),
        rate_bps: Some(1024 * 1024),
        eta_secs: Some(65),
        message: None,
        error_code: None,
        created_at: 100,
        updated_at: 200,
        started_at: Some(110),
        finished_at: None,
        resumable: true,
    }
}

#[test]
fn apply_daemon_event_handles_chunked_snapshot_upsert_remove_and_shutdown() {
    let mut map = HashMap::new();
    let mut pending = Vec::new();

    // Chunk 0 of 2 must not clear previous entries until done.
    map.insert("old".into(), sample_job("old", "completed"));
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Snapshot {
            protocol_version: 1,
            seq: 1,
            chunk_index: 0,
            chunk_count: 2,
            done: false,
            jobs: vec![sample_job("j1", "running")],
        }
    ));
    assert!(map.contains_key("old"));

    // Final chunk replaces map atomically with assembled snapshot.
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Snapshot {
            protocol_version: 1,
            seq: 1,
            chunk_index: 1,
            chunk_count: 2,
            done: true,
            jobs: vec![sample_job("j2", "queued")],
        }
    ));
    assert!(!map.contains_key("old"));
    assert_eq!(map.len(), 2);

    // Upsert updates existing job.
    let mut j1_done = sample_job("j1", "completed");
    j1_done.progress_done = 10;
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Upsert {
            seq: 2,
            job: Box::new(j1_done),
        }
    ));
    assert_eq!(map["j1"].state, "completed");

    // Remove deletes job.
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Remove {
            seq: 3,
            job_id: "j2".into(),
        }
    ));
    assert!(!map.contains_key("j2"));

    // Heartbeat keeps stream alive; Shutdown ends it.
    assert!(apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Heartbeat { seq: 4 }
    ));
    assert!(!apply_daemon_event(
        &mut map,
        &mut pending,
        DaemonEvent::Shutdown { seq: 5 }
    ));
}

#[test]
fn detect_job_transitions_skips_initial_and_emits_terminal_transitions() {
    let prev = HashMap::from([
        ("j1".to_string(), "running".to_string()),
        ("j2".to_string(), "completed".to_string()),
    ]);
    let mut j1 = sample_job("j1", "failed");
    j1.error_code = Some("OFFLINE".into());
    let j2 = sample_job("j2", "completed");
    let j3 = sample_job("j3", "completed"); // newly observed terminal job -> no false positive

    let transitions = detect_job_transitions(&prev, &[j1, j2, j3]);
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].job_id, "j1");
    assert_eq!(transitions[0].from_state, "running");
    assert_eq!(transitions[0].to_state, "failed");
    assert_eq!(transitions[0].error_code.as_deref(), Some("OFFLINE"));
}

#[test]
fn progress_formatting_and_bucket_counts() {
    let mut job = sample_job("j1", "running");
    assert_eq!(compute_progress_fraction(&job), Some(0.5));

    // Falls back to item count when bytes_total is missing or zero.
    job.bytes_total = None;
    job.progress_done = 3;
    job.progress_total = Some(12);
    assert_eq!(compute_progress_fraction(&job), Some(0.25));

    // Clamps over-100% values.
    job.progress_done = 20;
    assert_eq!(compute_progress_fraction(&job), Some(1.0));

    assert_eq!(format_rate_bps(None), "-");
    assert_eq!(format_rate_bps(Some(0)), "-");
    assert!(format_rate_bps(Some(1024 * 1024)).ends_with("/s"));
    assert_eq!(format_eta_secs(None), "-");
    assert_eq!(format_eta_secs(Some(45)), "45秒");
    assert_eq!(format_eta_secs(Some(65)), "1分05秒");
    assert_eq!(format_eta_secs(Some(3660)), "1時間01分");

    let jobs = vec![
        sample_job("a", "running"),
        sample_job("b", "pausing"),
        sample_job("c", "queued"),
        sample_job("d", "blocked"),
        sample_job("e", "completed"),
    ];
    assert_eq!(count_job_buckets(&jobs), (2, 1, 1));

    let (lbl, _) = job_state_label_and_color("paused", Some("preempted"));
    assert!(lbl.contains("自動再開待ち"));
    assert!(canonical_catalog_path_for_ipc(Path::new("wing-photovault.toml"), "").is_none());
    assert!(
        canonical_catalog_path_for_ipc(Path::new("wing-photovault.toml"), "vault.db").is_some()
    );
}

fn test_tempdir(tag: &str) -> TempDirGuard {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("wingpv-mini-ui-{tag}-{pid}-{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test tempdir");
    TempDirGuard(dir)
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_wingpv_bin() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "wingpv.exe"
    } else {
        "wingpv"
    };
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for anc in manifest.ancestors().take(4) {
        for profile in ["debug", "release"] {
            let cand = anc.join("target").join(profile).join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn write_minimal_vault(dir: &Path, name: &str, host_id: &str) -> (PathBuf, PathBuf) {
    let db_path = dir.join(format!("{name}.db"));
    let cfg_path = dir.join(format!("{name}.toml"));
    let root = dir.join(format!("{name}_storage"));
    std::fs::create_dir_all(&root).unwrap();
    let cfg = format!(
        "[host]\nid = \"{host_id}\"\nname = \"Test Host\"\n\n[general]\ndb_path = \"{}\"\n\n[[storages]]\nid = \"ssd_hot\"\nroot = \"{}\"\nmedia = \"ssd\"\ntier = \"hot\"\naccess_mode = \"managed\"\nbackup_mode = \"none\"\n",
        db_path.to_string_lossy().replace('\\', "/"),
        root.to_string_lossy().replace('\\', "/"),
    );
    std::fs::write(&cfg_path, cfg).unwrap();
    (cfg_path, db_path)
}

fn wait_for_cond<F: Fn() -> bool>(timeout: Duration, desc: &str, f: F) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {desc}");
}

fn ipc_ping_status(endpoint: &IpcEndpoint) -> bool {
    let Ok(mut stream) = IpcStream::connect_with_timeout(endpoint, Duration::from_millis(150))
    else {
        return false;
    };
    let _ = write_json_line_with_timeout(
        &mut stream,
        &DaemonRequest::Status,
        Duration::from_millis(200),
    );
    let ok = matches!(
        read_bounded_line_with_timeout(&mut stream, MAX_IPC_LINE_BYTES, Duration::from_millis(300)),
        Ok(Some(line)) if line.contains("\"ok\":true")
    );
    stream.assume_flushed();
    ok
}

fn ipc_shutdown(endpoint: &IpcEndpoint) {
    if let Ok(mut stream) = IpcStream::connect_with_timeout(endpoint, Duration::from_millis(200)) {
        let _ = write_json_line_with_timeout(
            &mut stream,
            &DaemonRequest::Shutdown,
            Duration::from_millis(300),
        );
        stream.assume_flushed();
    }
}

struct DaemonGuard {
    child: std::process::Child,
    endpoint: IpcEndpoint,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        ipc_shutdown(&self.endpoint);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn configure_does_not_busy_poll_on_repeated_same_target_repaints() {
    let dir = test_tempdir("poll");
    let (cfg_path, db_path) = write_minimal_vault(dir.path(), "poll", "poll-host");
    let ctx = egui::Context::default();
    let monitor = JobsMonitor::default();
    let fake_bin = PathBuf::from("nonexistent-wingpv-poll-test-bin");
    let db_str = db_path.to_string_lossy().into_owned();
    let cfg_bytes = std::fs::read(&cfg_path).unwrap();

    monitor.configure(
        fake_bin.clone(),
        cfg_path.clone(),
        db_str.clone(),
        cfg_bytes.clone(),
        ctx.clone(),
    );
    wait_for_cond(Duration::from_secs(3), "initial cli poll", || {
        monitor.cli_poll_count() >= 1 && !monitor.snapshot().loading
    });

    for _ in 0..40 {
        monitor.configure(
            fake_bin.clone(),
            cfg_path.clone(),
            db_str.clone(),
            cfg_bytes.clone(),
            ctx.clone(),
        );
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        monitor.cli_poll_count(),
        1,
        "repeated configure() with identical target must not bypass poll interval"
    );
    monitor.clear();
}

#[test]
fn ipc_subscription_falls_back_to_cli_on_silent_listener_and_heartbeat_stall() {
    let ctx = egui::Context::default();
    let fake_bin = PathBuf::from("nonexistent-wingpv-stall-test-bin");

    // Case 1: Accepts Subscribe, sends nothing -> falls back after initial_snapshot deadline.
    {
        let dir = test_tempdir("silent");
        let (cfg_path, db_path) = write_minimal_vault(dir.path(), "silent", "stall-host");
        let cat_path = canonical_catalog_path_for_ipc(&cfg_path, &db_path.to_string_lossy()).unwrap();
        let endpoint = IpcEndpoint::for_catalog_path(&cat_path);
        let listener = wing_photovault_core::ipc::IpcListener::bind(&endpoint).unwrap();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().expect("accept silent client");
            let _ = read_bounded_line_with_timeout(
                &mut stream,
                MAX_IPC_LINE_BYTES,
                Duration::from_secs(2),
            );
            let _ = stop_rx.recv_timeout(Duration::from_secs(3));
            stream.assume_flushed();
        });

        let monitor = JobsMonitor::default();
        monitor.set_ipc_timeouts_for_test(IpcSubTimeouts {
            read: Duration::from_millis(50),
            initial_snapshot: Duration::from_millis(150),
            heartbeat: Duration::from_millis(150),
        });
        let cfg_bytes = std::fs::read(&cfg_path).unwrap();
        monitor.configure(
            fake_bin.clone(),
            cfg_path,
            db_path.to_string_lossy().into_owned(),
            cfg_bytes,
            ctx.clone(),
        );
        wait_for_cond(Duration::from_secs(3), "fallback from silent IPC", || {
            matches!(monitor.snapshot().source, MonitorSource::CliPolling)
        });
        monitor.clear();
        let _ = stop_tx.send(());
        let _ = server.join();
    }

    // Case 2: Sends initial Snapshot, then stops heartbeats -> falls back after heartbeat deadline.
    {
        let dir = test_tempdir("hbstall");
        let (cfg_path, db_path) = write_minimal_vault(dir.path(), "hbstall", "stall-host");
        let cat_path = canonical_catalog_path_for_ipc(&cfg_path, &db_path.to_string_lossy()).unwrap();
        let endpoint = IpcEndpoint::for_catalog_path(&cat_path);
        let listener = wing_photovault_core::ipc::IpcListener::bind(&endpoint).unwrap();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let mut stream = listener.accept().expect("accept hbstall client");
            let _ = read_bounded_line_with_timeout(
                &mut stream,
                MAX_IPC_LINE_BYTES,
                Duration::from_secs(2),
            );
            let snap = DaemonEvent::Snapshot {
                protocol_version: 1,
                seq: 1,
                chunk_index: 0,
                chunk_count: 1,
                done: true,
                jobs: vec![sample_job("j1", "running")],
            };
            let _ = write_json_line_with_timeout(&mut stream, &snap, Duration::from_millis(300));
            let _ = stop_rx.recv_timeout(Duration::from_secs(3));
            stream.assume_flushed();
        });

        let monitor = JobsMonitor::default();
        monitor.set_ipc_timeouts_for_test(IpcSubTimeouts {
            read: Duration::from_millis(50),
            initial_snapshot: Duration::from_millis(200),
            heartbeat: Duration::from_millis(200),
        });
        let cfg_bytes = std::fs::read(&cfg_path).unwrap();
        monitor.configure(
            fake_bin,
            cfg_path,
            db_path.to_string_lossy().into_owned(),
            cfg_bytes,
            ctx,
        );
        wait_for_cond(Duration::from_secs(3), "initial IPC snapshot", || {
            matches!(monitor.snapshot().source, MonitorSource::DaemonIpc { .. })
        });
        wait_for_cond(Duration::from_secs(3), "fallback after heartbeat stall", || {
            matches!(monitor.snapshot().source, MonitorSource::CliPolling)
        });
        monitor.clear();
        let _ = stop_tx.send(());
        let _ = server.join();
    }
}

#[test]
fn request_refresh_resubscribes_and_clears_loading_only_after_full_snapshot() {
    let dir = test_tempdir("refresh");
    let (cfg_path, db_path) = write_minimal_vault(dir.path(), "refresh", "refresh-host");
    let cat_path = canonical_catalog_path_for_ipc(&cfg_path, &db_path.to_string_lossy()).unwrap();
    let endpoint = IpcEndpoint::for_catalog_path(&cat_path);
    let listener = wing_photovault_core::ipc::IpcListener::bind(&endpoint).unwrap();
    let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

    let server = thread::spawn(move || {
        // Connection 1: chunk 0 -> chunk 1 (done=true) -> heartbeats
        {
            let mut s = listener.accept().expect("accept 1");
            accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = read_bounded_line_with_timeout(&mut s, MAX_IPC_LINE_BYTES, Duration::from_secs(2));
            let c0 = DaemonEvent::Snapshot {
                protocol_version: 1,
                seq: 1,
                chunk_index: 0,
                chunk_count: 2,
                done: false,
                jobs: vec![sample_job("j1", "running")],
            };
            let c1 = DaemonEvent::Snapshot {
                protocol_version: 1,
                seq: 1,
                chunk_index: 1,
                chunk_count: 2,
                done: true,
                jobs: vec![sample_job("j2", "queued")],
            };
            let _ = write_json_line_with_timeout(&mut s, &c0, Duration::from_millis(300));
            let _ = write_json_line_with_timeout(&mut s, &c1, Duration::from_millis(300));
            for seq in 2..=30 {
                let hb = DaemonEvent::Heartbeat { seq };
                if write_json_line_with_timeout(&mut s, &hb, Duration::from_millis(200)).is_err() {
                    break;
                }
                if accepts_srv.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            s.assume_flushed();
        }
        // Connection 2: triggered by request_refresh()
        {
            let mut s = listener.accept().expect("accept 2");
            accepts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = read_bounded_line_with_timeout(&mut s, MAX_IPC_LINE_BYTES, Duration::from_secs(2));
            // Wait until test confirms loading stays true before full snapshot arrives
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
            let full = DaemonEvent::Snapshot {
                protocol_version: 1,
                seq: 10,
                chunk_index: 0,
                chunk_count: 1,
                done: true,
                jobs: vec![sample_job("j1", "completed")],
            };
            let _ = write_json_line_with_timeout(&mut s, &full, Duration::from_millis(300));
            thread::sleep(Duration::from_millis(200));
            s.assume_flushed();
        }
    });

    let ctx = egui::Context::default();
    let monitor = JobsMonitor::default();
    monitor.set_ipc_timeouts_for_test(IpcSubTimeouts {
        read: Duration::from_millis(50),
        initial_snapshot: Duration::from_secs(2),
        heartbeat: Duration::from_secs(2),
    });
    let cfg_bytes = std::fs::read(&cfg_path).unwrap();
    monitor.configure(
        PathBuf::from("nonexistent-wingpv-refresh-bin"),
        cfg_path,
        db_path.to_string_lossy().into_owned(),
        cfg_bytes,
        ctx,
    );

    wait_for_cond(Duration::from_secs(3), "first full snapshot", || {
        let snap = monitor.snapshot();
        !snap.loading && snap.jobs.len() == 2
    });

    monitor.request_refresh();
    assert!(monitor.snapshot().loading);
    wait_for_cond(Duration::from_secs(3), "resubscribe connection", || {
        accepts.load(std::sync::atomic::Ordering::SeqCst) >= 2
    });
    assert!(
        monitor.snapshot().loading,
        "loading must remain true until the refreshed full snapshot arrives"
    );
    let _ = release_tx.send(());

    wait_for_cond(Duration::from_secs(3), "second full snapshot", || {
        let snap = monitor.snapshot();
        !snap.loading && snap.jobs.len() == 1 && snap.jobs[0].state == "completed"
    });
    monitor.clear();
    let _ = server.join();
}

#[test]
fn saved_config_target_prevents_stopping_wrong_daemon_across_a_and_b() {
    let Some(wingpv_bin) = test_wingpv_bin() else {
        eprintln!("skipping dual-daemon test: wingpv binary not built in target/");
        return;
    };
    let dir = test_tempdir("dual-daemon");
    let (cfg_a, db_a) = write_minimal_vault(dir.path(), "vault_a", "dual-host");
    let (cfg_b, db_b) = write_minimal_vault(dir.path(), "vault_b", "dual-host");

    for cfg in [&cfg_a, &cfg_b] {
        let out = Command::new(&wingpv_bin)
            .args(["--config", cfg.to_str().unwrap(), "db", "init"])
            .output()
            .expect("db init");
        assert!(
            out.status.success(),
            "db init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let cat_a = canonical_catalog_path_for_ipc(&cfg_a, &db_a.to_string_lossy()).unwrap();
    let cat_b = canonical_catalog_path_for_ipc(&cfg_b, &db_b.to_string_lossy()).unwrap();
    let ep_a = IpcEndpoint::for_catalog_path(&cat_a);
    let ep_b = IpcEndpoint::for_catalog_path(&cat_b);

    let spawn_daemon = |cfg: &Path, ep: IpcEndpoint| -> DaemonGuard {
        let child = Command::new(&wingpv_bin)
            .args(["--config", cfg.to_str().unwrap(), "daemon", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon");
        wait_for_cond(Duration::from_secs(5), "daemon IPC ready", || {
            ipc_ping_status(&ep)
        });
        DaemonGuard {
            child,
            endpoint: ep,
        }
    };

    let _daemon_a = spawn_daemon(&cfg_a, ep_a.clone());
    let _daemon_b = spawn_daemon(&cfg_b, ep_b.clone());

    let ctx = egui::Context::default();
    let mut app = crate::app::WingUiApp::with_config_path(cfg_a.clone());
    app.wingpv_bin = wingpv_bin.clone();
    app.sync_jobs_monitor(&ctx);
    wait_for_cond(Duration::from_secs(5), "monitor connected to daemon A", || {
        matches!(
            app.jobs_monitor.snapshot().source,
            MonitorSource::DaemonIpc { ref endpoint } if endpoint == ep_a.display()
        )
    });

    // 1. Editing draft.db_path to B while dirty clears target and must NOT stop A or B.
    app.draft.db_path = db_b.to_string_lossy().into_owned();
    app.dirty = true;
    assert_eq!(
        app.monitor_target_state(),
        crate::app::MonitorTargetState::UnsavedOrSwitching
    );
    app.sync_jobs_monitor(&ctx);
    app.jobs_monitor.stop_daemon(ctx.clone());
    thread::sleep(Duration::from_millis(250));
    assert!(ipc_ping_status(&ep_a), "daemon A must remain alive while dirty");
    assert!(ipc_ping_status(&ep_b), "daemon B must remain alive while dirty");

    // 2. Changing only config_path via set_paths (mid-switch) clears target and must NOT stop A or B.
    app.dirty = false;
    app.set_paths(cfg_b.clone(), wingpv_bin);
    assert_eq!(
        app.monitor_target_state(),
        crate::app::MonitorTargetState::UnsavedOrSwitching
    );
    app.sync_jobs_monitor(&ctx);
    app.jobs_monitor.stop_daemon(ctx.clone());
    thread::sleep(Duration::from_millis(250));
    assert!(ipc_ping_status(&ep_a), "daemon A must remain alive mid-switch");
    assert!(ipc_ping_status(&ep_b), "daemon B must remain alive mid-switch");

    // 3. Loading cfg_b switches target cleanly to B; stopping stops B while A stays alive.
    app.load_from_path(cfg_b, &ctx);
    app.sync_jobs_monitor(&ctx);
    wait_for_cond(Duration::from_secs(5), "monitor connected to daemon B", || {
        matches!(
            app.jobs_monitor.snapshot().source,
            MonitorSource::DaemonIpc { ref endpoint } if endpoint == ep_b.display()
        )
    });
    app.jobs_monitor.stop_daemon(ctx);
    wait_for_cond(Duration::from_secs(5), "daemon B stopped", || {
        !ipc_ping_status(&ep_b)
    });
    assert!(ipc_ping_status(&ep_a), "daemon A must stay alive after stopping B");
    app.jobs_monitor.clear();
}

#[test]
fn external_overwrite_of_same_config_path_blocks_stop_and_requires_reload() {
    let Some(wingpv_bin) = test_wingpv_bin() else {
        eprintln!("skipping external-overwrite test: wingpv binary not built in target/");
        return;
    };
    let dir = test_tempdir("ext-overwrite");
    let (cfg_a, db_a) = write_minimal_vault(dir.path(), "vault_a", "ext-host");
    let (cfg_b, db_b) = write_minimal_vault(dir.path(), "vault_b", "ext-host");
    let toml_a = std::fs::read(&cfg_a).unwrap();
    let toml_b = std::fs::read(&cfg_b).unwrap();
    let active_cfg = dir.path().join("active.toml");
    std::fs::write(&active_cfg, &toml_a).unwrap();

    for cfg in [&cfg_a, &cfg_b] {
        let out = Command::new(&wingpv_bin)
            .args(["--config", cfg.to_str().unwrap(), "db", "init"])
            .output()
            .expect("db init");
        assert!(
            out.status.success(),
            "db init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let cat_a = canonical_catalog_path_for_ipc(&active_cfg, &db_a.to_string_lossy()).unwrap();
    let cat_b = canonical_catalog_path_for_ipc(&active_cfg, &db_b.to_string_lossy()).unwrap();
    let ep_a = IpcEndpoint::for_catalog_path(&cat_a);
    let ep_b = IpcEndpoint::for_catalog_path(&cat_b);

    let spawn_daemon = |cfg: &Path, ep: IpcEndpoint| -> DaemonGuard {
        let child = Command::new(&wingpv_bin)
            .args(["--config", cfg.to_str().unwrap(), "daemon", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon");
        wait_for_cond(Duration::from_secs(5), "daemon IPC ready", || {
            ipc_ping_status(&ep)
        });
        DaemonGuard {
            child,
            endpoint: ep,
        }
    };

    let _daemon_a = spawn_daemon(&cfg_a, ep_a.clone());
    let _daemon_b = spawn_daemon(&cfg_b, ep_b.clone());

    let ctx = egui::Context::default();
    let mut app = crate::app::WingUiApp::with_config_path(active_cfg.clone());
    app.wingpv_bin = wingpv_bin.clone();
    app.jobs_monitor
        .set_config_check_interval_for_test(Duration::from_millis(80));
    app.sync_jobs_monitor(&ctx);
    wait_for_cond(Duration::from_secs(5), "monitor connected to daemon A", || {
        matches!(
            app.jobs_monitor.snapshot().source,
            MonitorSource::DaemonIpc { ref endpoint } if endpoint == ep_a.display()
        )
    });

    // 1. Background rate-limited detection: overwrite active.toml with B while connected to A.
    std::fs::write(&active_cfg, &toml_b).unwrap();
    wait_for_cond(
        Duration::from_secs(3),
        "worker detects external overwrite automatically",
        || {
            app.monitor_target_state() == crate::app::MonitorTargetState::ExternalFileChanged
                && matches!(
                    app.jobs_monitor.snapshot().source,
                    MonitorSource::Disconnected
                )
        },
    );
    app.sync_jobs_monitor(&ctx);
    assert_eq!(
        app.monitor_target_state(),
        crate::app::MonitorTargetState::ExternalFileChanged
    );
    assert!(ipc_ping_status(&ep_a), "daemon A must stay alive");
    assert!(ipc_ping_status(&ep_b), "daemon B must stay alive");

    // 2. Pre-detection strict pre-operation verification: reload A with a long check interval,
    //    overwrite active.toml with B, and immediately invoke stop_daemon BEFORE periodic check.
    std::fs::write(&active_cfg, &toml_a).unwrap();
    app.jobs_monitor
        .set_config_check_interval_for_test(Duration::from_secs(60));
    app.load_from_path(active_cfg.clone(), &ctx);
    app.wingpv_bin = wingpv_bin;
    app.sync_jobs_monitor(&ctx);
    wait_for_cond(Duration::from_secs(5), "reconnected to daemon A", || {
        matches!(
            app.jobs_monitor.snapshot().source,
            MonitorSource::DaemonIpc { ref endpoint } if endpoint == ep_a.display()
        )
    });
    std::fs::write(&active_cfg, &toml_b).unwrap();
    app.jobs_monitor.stop_daemon(ctx.clone());
    wait_for_cond(Duration::from_secs(3), "stop refused on external change", || {
        matches!(app.jobs_monitor.snapshot().last_action, Some((false, _)))
    });
    assert_eq!(
        app.monitor_target_state(),
        crate::app::MonitorTargetState::ExternalFileChanged
    );
    assert!(
        ipc_ping_status(&ep_a),
        "daemon A must stay alive after external overwrite"
    );
    assert!(
        ipc_ping_status(&ep_b),
        "daemon B must NOT be stopped by stale UI after external overwrite"
    );

    // 3. Reloading active.toml switches cleanly to B; stopping B leaves A alive.
    app.load_from_path(active_cfg, &ctx);
    assert!(matches!(
        app.monitor_target_state(),
        crate::app::MonitorTargetState::Ready { .. }
    ));
    app.sync_jobs_monitor(&ctx);
    wait_for_cond(Duration::from_secs(5), "monitor connected to daemon B", || {
        matches!(
            app.jobs_monitor.snapshot().source,
            MonitorSource::DaemonIpc { ref endpoint } if endpoint == ep_b.display()
        )
    });
    app.jobs_monitor.stop_daemon(ctx);
    wait_for_cond(Duration::from_secs(5), "daemon B stopped", || {
        !ipc_ping_status(&ep_b)
    });
    assert!(ipc_ping_status(&ep_a), "daemon A must stay alive after stopping B");
    app.jobs_monitor.clear();
}

#[test]
fn repeated_frames_do_not_scale_config_reads_or_canonicalize_with_frame_count() {
    let dir = test_tempdir("frame-io");
    let (cfg_path, _db_path) = write_minimal_vault(dir.path(), "frame_io", "frame-host");
    let ctx = egui::Context::default();
    let mut app = crate::app::WingUiApp::with_config_path(cfg_path);
    app.wingpv_bin = PathBuf::from("nonexistent-wingpv-frame-io-bin");

    app.sync_jobs_monitor(&ctx);
    wait_for_cond(Duration::from_secs(3), "initial poll and resolve", || {
        app.jobs_monitor.cli_poll_count() >= 1 && !app.jobs_monitor.snapshot().loading
    });

    for _ in 0..100 {
        app.sync_jobs_monitor(&ctx);
        let _ = app.monitor_target_state();
        thread::sleep(Duration::from_millis(2));
    }

    assert_eq!(
        app.jobs_monitor.canonicalize_count(),
        1,
        "canonicalize must run once per generation off the UI thread, not per frame"
    );
    assert!(
        app.jobs_monitor.config_read_count() <= 2,
        "config reads must be rate-limited, not proportional to 100 frames (got {})",
        app.jobs_monitor.config_read_count()
    );
    assert_eq!(
        app.jobs_monitor.cli_poll_count(),
        1,
        "cli polling must remain rate-limited during repeated frames"
    );
    app.jobs_monitor.clear();
}

#[test]
fn short_lived_job_after_initial_empty_snapshot_is_detected_and_deduplicated_on_reconnect() {
    let monitor = JobsMonitor::default();
    let gen = 1u64;
    {
        let (lock, _) = &*monitor.shared;
        let mut g = lock.lock().unwrap();
        g.generation = gen;
    }

    // 1. Initial empty snapshot establishes baseline without emitting notifications.
    assert!(update_snapshot_jobs(
        &monitor.shared,
        gen,
        MonitorSource::CliPolling,
        vec![],
        None,
    ));
    assert!(monitor.drain_pending_notifications().is_empty());

    // 2. Short-lived job started and finished between polls -> MUST be detected & notified.
    let mut fast_done = sample_job("fast-1", "completed");
    fast_done.updated_at = 500;
    fast_done.finished_at = Some(500);
    assert!(update_snapshot_jobs(
        &monitor.shared,
        gen,
        MonitorSource::CliPolling,
        vec![fast_done.clone()],
        None,
    ));
    let batch1 = monitor.drain_pending_notifications();
    assert_eq!(batch1.completed.len(), 1);
    assert_eq!(batch1.completed[0].job_id, "fast-1");

    // 3. Repeated snapshot / reconnect containing the same terminal job -> NO duplicate.
    assert!(update_snapshot_jobs(
        &monitor.shared,
        gen,
        MonitorSource::CliPolling,
        vec![fast_done.clone()],
        None,
    ));
    assert!(monitor.drain_pending_notifications().is_empty());

    // 4. Non-empty baseline ignores older pre-existing history reappearing, notifies new failures.
    let mut old_hist = sample_job("old-1", "completed");
    old_hist.updated_at = 100;
    old_hist.finished_at = Some(100);
    let monitor2 = JobsMonitor::default();
    {
        let (lock, _) = &*monitor2.shared;
        lock.lock().unwrap().generation = 1;
    }
    update_snapshot_jobs(
        &monitor2.shared,
        1,
        MonitorSource::CliPolling,
        vec![old_hist.clone()],
        None,
    );
    assert!(monitor2.drain_pending_notifications().is_empty());

    let mut older_reappear = sample_job("older-0", "completed");
    older_reappear.updated_at = 50;
    older_reappear.finished_at = Some(50);
    let mut new_fail = sample_job("new-fail", "failed");
    new_fail.updated_at = 250;
    new_fail.finished_at = Some(250);
    update_snapshot_jobs(
        &monitor2.shared,
        1,
        MonitorSource::CliPolling,
        vec![old_hist, older_reappear, new_fail],
        None,
    );
    let batch2 = monitor2.drain_pending_notifications();
    assert_eq!(batch2.completed.len(), 0, "older history row must not notify");
    assert_eq!(batch2.attention.len(), 1);
    assert_eq!(batch2.attention[0].job_id, "new-fail");

    // 5. Resumed job re-entering running then completing notifies again.
    let mut resumed = sample_job("new-fail", "running");
    resumed.updated_at = 300;
    resumed.finished_at = None;
    update_snapshot_jobs(&monitor2.shared, 1, MonitorSource::CliPolling, vec![resumed], None);
    assert!(monitor2.drain_pending_notifications().is_empty());

    let mut resumed_done = sample_job("new-fail", "completed");
    resumed_done.updated_at = 350;
    resumed_done.finished_at = Some(350);
    update_snapshot_jobs(
        &monitor2.shared,
        1,
        MonitorSource::CliPolling,
        vec![resumed_done],
        None,
    );
    let batch3 = monitor2.drain_pending_notifications();
    assert_eq!(batch3.completed.len(), 1);
    assert_eq!(batch3.completed[0].job_id, "new-fail");
}

#[test]
fn cancelled_and_completed_flood_never_evicts_failed_notifications() {
    let ev = |id: &str, to_state: &str| JobTransitionEvent {
        job_id: id.to_string(),
        op_type: "backup".to_string(),
        from_state: "running".to_string(),
        to_state: to_state.to_string(),
        message: None,
        error_code: None,
    };

    // 1. 1 failed followed by 25 cancelled -> failed preserved, 0 cancelled queued.
    let mut batch = PendingNotificationBatch::default();
    batch.push(ev("fail-1", "failed"));
    for i in 0..25 {
        batch.push(ev(&format!("cancel-{i}"), "cancelled"));
    }
    assert_eq!(batch.attention.len(), 1);
    assert_eq!(batch.attention[0].job_id, "fail-1");
    assert_eq!(batch.completed.len(), 0);
    assert_eq!(batch.overflow_attention, 0);
    assert_eq!(batch.overflow_completed, 0);

    // 2. 1 failed + 30 completed -> failed preserved, completed capped at 20 with overflow=10.
    for i in 0..30 {
        batch.push(ev(&format!("done-{i}"), "completed"));
    }
    assert_eq!(batch.attention.len(), 1);
    assert_eq!(batch.attention[0].job_id, "fail-1");
    assert_eq!(batch.completed.len(), MAX_RECENT_TRANSITIONS);
    assert_eq!(batch.overflow_completed, 10);

    // 3. 25 attention events -> capped at 20 with overflow_attention=5.
    let mut att_batch = PendingNotificationBatch::default();
    for i in 0..25 {
        att_batch.push(ev(&format!("att-{i}"), "blocked"));
    }
    assert_eq!(att_batch.attention.len(), MAX_RECENT_TRANSITIONS);
    assert_eq!(att_batch.overflow_attention, 5);
}

#[test]
fn reblocked_same_job_between_polls_notifies_while_reconnect_does_not_duplicate() {
    let monitor = JobsMonitor::default();
    {
        let (lock, _) = &*monitor.shared;
        lock.lock().unwrap().generation = 1;
    }

    let mut blocked_1 = sample_job("job-x", "blocked");
    blocked_1.started_at = Some(90);
    blocked_1.updated_at = 100;
    blocked_1.finished_at = Some(100);

    // 1. Initial baseline snapshot -> 0 notifications.
    update_snapshot_jobs(
        &monitor.shared,
        1,
        MonitorSource::CliPolling,
        vec![blocked_1.clone()],
        None,
    );
    assert!(monitor.drain_pending_notifications().is_empty());

    // 2. Reconnect / identical snapshot -> 0 notifications (no duplicate).
    update_snapshot_jobs(
        &monitor.shared,
        1,
        MonitorSource::CliPolling,
        vec![blocked_1],
        None,
    );
    assert!(monitor.drain_pending_notifications().is_empty());

    // 3. Same job resumed and re-blocked between polls (newer timestamps, never saw queued/running).
    let mut blocked_2 = sample_job("job-x", "blocked");
    blocked_2.started_at = Some(190);
    blocked_2.updated_at = 200;
    blocked_2.finished_at = Some(200);
    update_snapshot_jobs(
        &monitor.shared,
        1,
        MonitorSource::CliPolling,
        vec![blocked_2.clone()],
        None,
    );
    let batch = monitor.drain_pending_notifications();
    assert_eq!(batch.attention.len(), 1);
    assert_eq!(batch.attention[0].job_id, "job-x");
    assert_eq!(batch.attention[0].from_state, "retried");
    assert_eq!(batch.attention[0].to_state, "blocked");

    // 4. Reconnect with the same updated attempt snapshot -> 0 notifications.
    update_snapshot_jobs(
        &monitor.shared,
        1,
        MonitorSource::CliPolling,
        vec![blocked_2],
        None,
    );
    assert!(monitor.drain_pending_notifications().is_empty());
}

#[test]
fn format_resume_interrupted_summary_formats_dry_run_real_and_fallback() {
    let dry = format_resume_interrupted_summary(
        true,
        r#"{"dry_run":true,"detected_interrupted":3,"recovered_and_queued":1,"blocked":2,"skipped":0}"#,
    );
    assert_eq!(
        dry,
        "復旧プレビュー: 検出 3 件 / 再開可能 1 件 / 保留 2 件 / スキップ 0 件"
    );

    let real = format_resume_interrupted_summary(
        false,
        r#"{"dry_run":false,"detected_interrupted":2,"recovered_and_queued":1,"blocked":1,"skipped":0,"dispatch_mode":"daemon"}"#,
    );
    assert_eq!(
        real,
        "中断ジョブ復旧: 検出 2 件 / 再キュー 1 件 / 保留 1 件 / スキップ 0 件 (dispatch=daemon)"
    );

    let fallback = format_resume_interrupted_summary(false, "not-json");
    assert_eq!(fallback, "中断ジョブ復旧: 実行が完了しました。");

    let parsed = parse_resume_interrupted_preview(
        r#"{"dry_run":true,"detected_interrupted":4,"recovered_and_queued":2,"blocked":1,"skipped":1}"#,
    )
    .unwrap();
    assert_eq!(parsed.detected_interrupted, 4);
    assert_eq!(parsed.recovered_and_queued, 2);
    assert_eq!(parsed.blocked, 1);
    assert_eq!(parsed.skipped, 1);
    assert_eq!(parse_resume_interrupted_preview("bad"), None);
}

#[test]
fn resume_interrupted_enforces_single_flight_per_target() {
    let monitor = JobsMonitor::default();
    let dir = test_tempdir("single-flight-recovery");
    let (cfg_path, db_path) = write_minimal_vault(dir.path(), "sf_rec", "sf-host");
    let ctx = egui::Context::default();
    let cfg_bytes = std::fs::read(&cfg_path).unwrap();
    monitor.configure(
        PathBuf::from("nonexistent-wingpv-single-flight"),
        cfg_path,
        db_path.to_string_lossy().into_owned(),
        cfg_bytes,
        ctx.clone(),
    );

    // Pre-mark recovery_in_progress to verify a concurrent click returns without overwriting state.
    {
        let (lock, _) = &*monitor.shared;
        let mut g = lock.lock().unwrap();
        g.snapshot.recovery_in_progress = true;
        g.snapshot.last_action = Some((true, "sentinel".to_string()));
    }
    monitor.resume_interrupted(true, ctx.clone());
    assert_eq!(
        monitor.snapshot().last_action,
        Some((true, "sentinel".to_string())),
        "second call while recovery_in_progress must be ignored"
    );

    // Release flag and verify a real call runs, reports error, and clears recovery_in_progress.
    {
        let (lock, _) = &*monitor.shared;
        lock.lock().unwrap().snapshot.recovery_in_progress = false;
    }
    monitor.resume_interrupted(false, ctx);
    wait_for_cond(
        Duration::from_secs(3),
        "single-flight recovery clears flag after error",
        || {
            let s = monitor.snapshot();
            !s.recovery_in_progress && matches!(s.last_action, Some((false, _)))
        },
    );
    monitor.clear();
}
