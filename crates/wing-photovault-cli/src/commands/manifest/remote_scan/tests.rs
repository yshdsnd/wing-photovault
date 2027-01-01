use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use wing_photovault_core::config::{
    Config, RemoteScanBinaryKind, RemoteScanConfig, StorageConfig,
};
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};
use wing_photovault_db::{Database, JobFilter, JobState, JobsDatabase};

use super::*;

fn setup_remote_env(storage_id: &str) -> (TempDir, Config, StorageConfig, JobSession, Database) {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("catalog.db");
    let st_root = tmp.path().join(storage_id);
    std::fs::create_dir_all(&st_root).unwrap();
    drop(Database::create_new(&db_path).unwrap());

    let storage = StorageConfig {
        id: storage_id.to_string(),
        root: st_root,
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-1".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: Some(RemoteScanConfig {
            ssh_host: "nas.local".into(),
            ssh_port: None,
            ssh_user: Some("wingscan".into()),
            identity_file: None,
            known_hosts_file: None,
            binary_kind: RemoteScanBinaryKind::WingpvAgent,
            remote_bin: "/opt/wing/bin/wingpv-agent".into(),
            remote_root: "/volume1/Photos".into(),
            remote_state_cache: None,
            changed_since: None,
            native_exif: true,
            cooldown_every: 0,
            cooldown_secs: 0,
            connect_timeout_secs: None,
        }),
    };
    let mut cfg = Config::default();
    cfg.general.db_path = db_path;
    cfg.host.id = "remote-scan-test-host".into();
    cfg.storages = vec![storage.clone()];

    let (session, db) = JobSession::start(
        &cfg,
        JobSessionSpec {
            op_type: "remote-scan".to_string(),
            op_group_id: Some("remote-scan-test".to_string()),
            args_json: "{}".to_string(),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Manual,
            catalog_lock: LockMode::Shared,
            initial_storage_locks: vec![(storage.id.clone(), LockMode::Exclusive)],
            declared_resources: JobSessionSpec::declare_resources(
                LockMode::Shared,
                vec![(storage.id.clone(), LockMode::Exclusive)],
            ),
            progress_unit: "files".to_string(),
        },
    )
    .unwrap();
    (tmp, cfg, storage, session, db)
}

fn find_wingpv_agent_bin() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "wingpv-agent.exe"
    } else {
        "wingpv-agent"
    };
    if let Some(explicit) = std::env::var_os("WINGPV_AGENT_BIN") {
        let p = PathBuf::from(explicit);
        assert!(
            p.exists(),
            "WINGPV_AGENT_BIN points to missing file: {}",
            p.display()
        );
        return p;
    }
    let cur = std::env::current_exe().expect("current_exe");
    for anc in cur.ancestors().skip(1) {
        let direct = anc.join(exe_name);
        if direct.exists() {
            return direct;
        }
        let debug = anc.join("debug").join(exe_name);
        if debug.exists() {
            return debug;
        }
        let release = anc.join("release").join(exe_name);
        if release.exists() {
            return release;
        }
    }
    panic!(
        "wingpv-agent binary ({exe_name}) not found from {}; run `cargo build --bin wingpv-agent` or set WINGPV_AGENT_BIN",
        cur.display()
    );
}

#[test]
fn read_bounded_line_rejects_oversized_line_without_oom() {
    let mut data = vec![b'a'; 128];
    data.push(b'\n');
    data.extend_from_slice(b"ok\n");
    let mut reader = BufReader::new(data.as_slice());

    assert!(matches!(
        read_bounded_line(&mut reader, 32).unwrap(),
        BoundedLine::TooLong
    ));
    match read_bounded_line(&mut reader, 32).unwrap() {
        BoundedLine::Line(s) => assert_eq!(s, "ok\n"),
        other => panic!(
            "expected following line after drain, got {}",
            match other {
                BoundedLine::Eof => "Eof",
                BoundedLine::TooLong => "TooLong",
                BoundedLine::Line(_) => "Line",
            }
        ),
    }
    assert!(matches!(
        read_bounded_line(&mut reader, 32).unwrap(),
        BoundedLine::Eof
    ));
}

#[test]
fn remote_scan_streams_real_wingpv_agent_and_imports_catalog() {
    let agent_bin = find_wingpv_agent_bin();

    let (tmp, cfg, storage, session, db) = setup_remote_env("nas_saturn");
    let job_id = session.job_id().to_string();
    let remote_src = tmp.path().join("remote_photos");
    std::fs::create_dir_all(remote_src.join("2026")).unwrap();
    std::fs::write(remote_src.join("2026/IMG_0001.JPG"), b"photo-one").unwrap();
    std::fs::write(remote_src.join("2026/IMG_0002.JPG"), b"photo-two").unwrap();

    let mut cmd = Command::new(agent_bin);
    cmd.args([
        "--storage",
        "nas_saturn",
        "--progress-format",
        "jsonl",
        "--job-id",
        &job_id,
        "--progress-every",
        "1",
        "--",
    ])
    .arg(&remote_src);

    run_remote_scan_with_command(
        &cfg,
        &storage,
        session,
        db,
        cmd,
        false,
        true,
        OutputFormat::Json,
    )
    .expect("remote scan with real wingpv-agent must succeed");

    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let job = jobs_db.get_job(&job_id).unwrap().unwrap();
    assert_eq!(job.state, JobState::Completed);
    assert_eq!(job.progress_done, 2);

    let db_ro = Database::open_read_only(&cfg.general.db_path).unwrap();
    let stats = db_ro
        .stats_filtered_uncached(&wing_photovault_db::StatsFilter::default())
        .unwrap();
    assert_eq!(stats.total_present_files, 2);
}

#[test]
fn remote_scan_cancels_promptly_during_agent_cooldown() {
    let agent_bin = find_wingpv_agent_bin();

    let (tmp, cfg, storage, session, db) = setup_remote_env("nas_cancel");
    let job_id = session.job_id().to_string();
    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let remote_src = tmp.path().join("remote_photos");
    std::fs::create_dir_all(remote_src.join("2026")).unwrap();
    std::fs::write(remote_src.join("2026/IMG_0001.JPG"), b"photo-one").unwrap();
    std::fs::write(remote_src.join("2026/IMG_0002.JPG"), b"photo-two").unwrap();

    let jobs_path_ctrl = jobs_path.clone();
    let job_id_ctrl = job_id.clone();
    let ctrl_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        let jdb = JobsDatabase::open_existing(&jobs_path_ctrl).unwrap();
        jdb.request_control(&job_id_ctrl, ControlRequest::Cancel, None)
            .unwrap();
    });

    let mut cmd = Command::new(agent_bin);
    cmd.args([
        "--storage",
        "nas_cancel",
        "--progress-format",
        "jsonl",
        "--job-id",
        &job_id,
        "--cooldown-every",
        "1",
        "--cooldown-secs",
        "6",
        "--",
    ])
    .arg(&remote_src);

    let started = Instant::now();
    run_remote_scan_with_command(
        &cfg,
        &storage,
        session,
        db,
        cmd,
        false,
        true,
        OutputFormat::Json,
    )
    .expect("cancelled remote scan exits cleanly");
    let elapsed = started.elapsed();
    ctrl_handle.join().unwrap();

    assert!(
        elapsed < Duration::from_secs(3),
        "6s cooldown must cancel promptly (elapsed={elapsed:?})"
    );
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let job = jobs_db.get_job(&job_id).unwrap().unwrap();
    assert_eq!(job.state, JobState::Cancelled);
}

#[test]
fn remote_scan_state_cache_ack_commits_on_success_and_skips_on_rejection() {
    let agent_bin = find_wingpv_agent_bin();

    // Case A: Happy path with --state-cache + --wait-cache-ack writes cache on run 1, skips on run 2.
    let (tmp, cfg, storage, session1, db1) = setup_remote_env("nas_cache_ok");
    let job_id1 = session1.job_id().to_string();
    let remote_src = tmp.path().join("remote_photos");
    let cache_path = tmp.path().join("state.tsv");
    std::fs::create_dir_all(remote_src.join("2026")).unwrap();
    std::fs::write(remote_src.join("2026/IMG_0001.CR3"), b"raw-one").unwrap();
    std::fs::write(remote_src.join("2026/IMG_0001.JPG"), b"photo-one").unwrap();
    std::fs::write(remote_src.join("2026/IMG_0002.JPG"), b"photo-two").unwrap();

    let mut cmd1 = Command::new(&agent_bin);
    cmd1.args([
        "--storage",
        "nas_cache_ok",
        "--progress-format",
        "jsonl",
        "--job-id",
        &job_id1,
        "--state-cache",
    ])
    .arg(&cache_path)
    .args(["--wait-cache-ack", "--"])
    .arg(&remote_src);

    run_remote_scan_with_command(
        &cfg,
        &storage,
        session1,
        db1,
        cmd1,
        true,
        true,
        OutputFormat::Json,
    )
    .expect("first ACKed scan must succeed");
    assert!(cache_path.exists(), "ACKed run must persist state_cache");

    // Run 2: unchanged -> emits 0 records, skips pairing, succeeds.
    let (session2, db2) = JobSession::start(
        &cfg,
        JobSessionSpec {
            op_type: "remote-scan".to_string(),
            op_group_id: Some("remote-scan-cache-2".to_string()),
            args_json: "{}".to_string(),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Manual,
            catalog_lock: LockMode::Shared,
            initial_storage_locks: vec![(storage.id.clone(), LockMode::Exclusive)],
            declared_resources: JobSessionSpec::declare_resources(
                LockMode::Shared,
                vec![(storage.id.clone(), LockMode::Exclusive)],
            ),
            progress_unit: "files".to_string(),
        },
    )
    .unwrap();
    let mut cmd2 = Command::new(&agent_bin);
    cmd2.args([
        "--storage",
        "nas_cache_ok",
        "--progress-format",
        "jsonl",
        "--job-id",
        session2.job_id(),
        "--state-cache",
    ])
    .arg(&cache_path)
    .args(["--wait-cache-ack", "--"])
    .arg(&remote_src);
    run_remote_scan_with_command(
        &cfg,
        &storage,
        session2,
        db2,
        cmd2,
        true,
        true,
        OutputFormat::Json,
    )
    .expect("second unchanged ACKed scan must succeed");

    // Case B: Receiver rejects mismatched storage_id -> does NOT send ACK -> cache file NOT created.
    let (tmp_b, cfg_b, storage_b, session_b, db_b) = setup_remote_env("nas_expected_b");
    let cache_b = tmp_b.path().join("state_b.tsv");
    let remote_b = tmp_b.path().join("remote_b");
    std::fs::create_dir_all(&remote_b).unwrap();
    std::fs::write(remote_b.join("IMG_0001.JPG"), b"photo-b").unwrap();

    let mut cmd_b = Command::new(&agent_bin);
    cmd_b
        .args([
            "--storage",
            "nas_wrong_id",
            "--progress-format",
            "jsonl",
            "--job-id",
            session_b.job_id(),
            "--state-cache",
        ])
        .arg(&cache_b)
        .args(["--wait-cache-ack", "--"])
        .arg(&remote_b);
    let err = run_remote_scan_with_command(
        &cfg_b,
        &storage_b,
        session_b,
        db_b,
        cmd_b,
        true,
        true,
        OutputFormat::Json,
    )
    .unwrap_err();
    assert!(err.to_string().contains("rejected 1"), "err={err}");
    assert!(
        !cache_b.exists(),
        "state_cache must NOT be saved when receiver rejects records and withholds ACK"
    );
}

#[test]
fn remote_scan_exit_255_blocks_job_with_ssh_connection_failed() {
    let (_tmp, cfg, storage, session, db) = setup_remote_env("nas_offline");
    let job_id = session.job_id().to_string();

    let cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "echo Host key verification failed 1>&2 & exit /b 255"]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", "echo 'Host key verification failed' >&2; exit 255"]);
        c
    };

    let err = run_remote_scan_with_command(
        &cfg,
        &storage,
        session,
        db,
        cmd,
        false,
        true,
        OutputFormat::Json,
    )
    .unwrap_err();
    assert!(err.to_string().contains("255"), "err={err}");

    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let jobs = jobs_db.list_jobs(&JobFilter::default()).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job_id, job_id);
    assert_eq!(jobs[0].state, JobState::Blocked);
    assert_eq!(jobs[0].error_code.as_deref(), Some("SSH_CONNECTION_FAILED"));
    assert!(
        jobs[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("Host key verification failed"),
        "job={:?}",
        jobs[0]
    );
}

#[test]
fn remote_scan_rejects_mismatched_storage_id_fail_closed() {
    let (_tmp, cfg, storage, session, db) = setup_remote_env("nas_expected");
    let job_id = session.job_id().to_string();
    let forged = serde_json::json!({
        "storage_id": "nas_other",
        "rel_path": "2026/evil.jpg",
        "file_name": "evil.jpg",
        "file_stem": "evil",
        "ext": "jpg",
        "byte_size": 5,
        "mtime_ns": 1700000000000000000i64,
        "ctime_ns": 1700000000000000000i64,
        "media_kind": "image",
        "format": "jpeg",
        "hash_algo": "blake3",
        "hash_hex": "0000000000000000000000000000000000000000000000000000000000000000"
    })
    .to_string();

    let tmp_dir = tempfile::tempdir().unwrap();
    let payload_file = tmp_dir.path().join("forged.jsonl");
    std::fs::write(&payload_file, format!("{forged}\n")).unwrap();

    let cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "type"]).arg(&payload_file);
        c
    } else {
        let mut c = Command::new("cat");
        c.arg(&payload_file);
        c
    };

    let err = run_remote_scan_with_command(
        &cfg,
        &storage,
        session,
        db,
        cmd,
        false,
        true,
        OutputFormat::Json,
    )
    .unwrap_err();
    assert!(err.to_string().contains("rejected 1"), "err={err}");

    let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
    let job = jobs_db.get_job(&job_id).unwrap().unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("MANIFEST_REJECTED"));

    let conn = rusqlite::Connection::open_with_flags(
        &cfg.general.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (run_status, err_count): (String, i64) = conn
        .query_row(
            "SELECT status, error_count FROM scan_runs WHERE mode = 'remote-scan' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(run_status, "failed");
    assert_eq!(err_count, 1);
}

#[test]
fn remote_scan_cancels_promptly_after_ack_and_when_stderr_stays_open() {
    // Case 1: Child emits EOF sentinel, reads ACK, then sleeps 6s with pipes still open.
    {
        let (_tmp, cfg, storage, session, db) = setup_remote_env("nas_hang_post_ack");
        let job_id = session.job_id().to_string();
        let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
        let jobs_path_ctrl = jobs_path.clone();
        let job_id_ctrl = job_id.clone();
        let ctrl_handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            let jdb = JobsDatabase::open_existing(&jobs_path_ctrl).unwrap();
            jdb.request_control(&job_id_ctrl, ControlRequest::Cancel, None)
                .unwrap();
        });

        let cmd = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-Command",
                "[Console]::Out.WriteLine('{\"_wingpv_eof\":true}'); [Console]::Out.Flush(); $null = [Console]::In.ReadLine(); Start-Sleep -Seconds 6",
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                "printf '%s\\n' '{\"_wingpv_eof\":true}'; IFS= read -r _ || true; exec sleep 6",
            ]);
            c
        };

        let started = Instant::now();
        run_remote_scan_with_command(
            &cfg,
            &storage,
            session,
            db,
            cmd,
            true,
            true,
            OutputFormat::Json,
        )
        .expect("cancelled post-ACK remote scan exits cleanly");
        let elapsed = started.elapsed();
        ctrl_handle.join().unwrap();

        assert!(
            elapsed < Duration::from_secs(3),
            "post-ACK hang must cancel promptly (elapsed={elapsed:?})"
        );
        let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
        assert_eq!(jobs_db.get_job(&job_id).unwrap().unwrap().state, JobState::Cancelled);
    }

    // Case 2: Child closes stdout immediately while keeping stderr open for 6s.
    {
        let (_tmp, cfg, storage, session, db) = setup_remote_env("nas_hang_stderr_open");
        let job_id = session.job_id().to_string();
        let jobs_path = JobsDatabase::default_path_for_catalog(&cfg.general.db_path);
        let jobs_path_ctrl = jobs_path.clone();
        let job_id_ctrl = job_id.clone();
        let ctrl_handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            let jdb = JobsDatabase::open_existing(&jobs_path_ctrl).unwrap();
            jdb.request_control(&job_id_ctrl, ControlRequest::Cancel, None)
                .unwrap();
        });

        let cmd = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-Command",
                "[Console]::Out.Close(); Start-Sleep -Seconds 6",
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "exec 1>&-; exec sleep 6"]);
            c
        };

        let started = Instant::now();
        run_remote_scan_with_command(
            &cfg,
            &storage,
            session,
            db,
            cmd,
            false,
            true,
            OutputFormat::Json,
        )
        .expect("cancelled stderr-open remote scan exits cleanly");
        let elapsed = started.elapsed();
        ctrl_handle.join().unwrap();

        assert!(
            elapsed < Duration::from_secs(3),
            "stderr-open hang must cancel promptly (elapsed={elapsed:?})"
        );
        let jobs_db = JobsDatabase::open_existing(&jobs_path).unwrap();
        assert_eq!(jobs_db.get_job(&job_id).unwrap().unwrap().state, JobState::Cancelled);
    }
}
