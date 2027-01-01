use super::*;
use rusqlite::Connection;
use tempfile::tempdir;
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};
use wing_photovault_db::{
    JobPriority, JobResourceSpec, JournalEntryInput, JournalOpType, JournalState, NewJobInput,
    ResourceKind, ResumePolicy,
};

fn write_test_config(dir: &Path, db_name: &str, host_id: &str, jobs_db: Option<&Path>) -> (PathBuf, PathBuf) {
    let db_path = dir.join(db_name);
    let cfg_path = dir.join(format!("{db_name}.toml"));
    let mut toml_body = format!(
        "[host]\nid = \"{host_id}\"\nname = \"Test Host\"\n\n[general]\ndb_path = \"{}\"\n",
        db_path.to_string_lossy().replace('\\', "/")
    );
    if let Some(jpath) = jobs_db {
        toml_body.push_str(&format!(
            "\n[jobs]\ndb_path = \"{}\"\n",
            jpath.to_string_lossy().replace('\\', "/")
        ));
    }
    std::fs::write(&cfg_path, toml_body).unwrap();
    (cfg_path, db_path)
}

fn default_list_args() -> JobsArgs {
    JobsArgs {
        subcommand: None,
        all: false,
        all_catalogs: false,
        state: vec![],
        limit: 50,
        detect_interrupted: false,
        resume_interrupted: false,
        dry_run: false,
        no_dispatch: false,
    }
}

fn new_job(
    catalog_path: &Path,
    catalog_id: Option<String>,
    host_id: &str,
    op_type: &str,
    op_group_id: Option<&str>,
) -> NewJobInput {
    NewJobInput {
        catalog_path: canonical_catalog_path_string(catalog_path),
        catalog_id,
        host_id: host_id.into(),
        op_type: op_type.into(),
        op_group_id: op_group_id.map(String::from),
        args_json: format!(r#"{{"schema_version":1,"argv":["{op_type}"]}}"#),
        priority: JobPriority::Normal,
        resume_policy: ResumePolicy::Auto,
        resources: vec![JobResourceSpec {
            kind: ResourceKind::Catalog,
            id: "catalog".into(),
            mode: LockMode::Shared,
        }],
    }
}

#[test]
fn jobs_list_and_purge_dry_run_do_not_create_missing_jobs_db() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path(), "catalog.db", "host-test", None);
    let expected_jobs_db = JobsDatabase::default_path_for_catalog(&db_path);
    assert!(!expected_jobs_db.exists());

    cmd_jobs(&cfg_path, &default_list_args(), OutputFormat::Json).unwrap();
    assert!(!expected_jobs_db.exists());

    let purge_args = JobsArgs {
        subcommand: Some(JobsSubcommand::Purge {
            older_than_days: Some(0),
            keep: Some(0),
            all_catalogs: false,
            dry_run: true,
        }),
        ..default_list_args()
    };
    cmd_jobs(&cfg_path, &purge_args, OutputFormat::Json).unwrap();
    assert!(!expected_jobs_db.exists());
}

#[test]
fn jobs_control_resume_detect_interrupted_and_follow_work_end_to_end() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path(), "catalog.db", "host-test", None);
    let cat_db = Database::create_new(&db_path).unwrap();
    let catalog_id = cat_db.ensure_catalog_id().unwrap();
    drop(cat_db);

    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    let job = jdb
        .create_job(&new_job(
            &db_path,
            Some(catalog_id),
            "host-test",
            "verify",
            Some("verify-1"),
        ))
        .unwrap();

    let (att, guard) = jdb.start_attempt(&job.job_id, 1234, &lock_dir).unwrap();

    // Pause via CLI command -> transitions Running -> Pausing.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Pause {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Pausing
    );

    // Worker honors pause and finishes attempt atomically, then releases lock.
    jdb.finish_attempt_and_transition(
        &job.job_id,
        &att.attempt_id,
        JobState::Paused,
        Some(PauseReason::User),
        Some(0),
        Some("paused at batch boundary"),
        None,
    )
    .unwrap();
    drop(guard);

    // Follow returns immediately for Paused state without hanging.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Follow {
                job_id: job.job_id.clone(),
                interval_ms: 50,
            }),
            ..default_list_args()
        },
        OutputFormat::Jsonl,
    )
    .unwrap();

    // Resume via CLI -> Paused -> Queued.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Queued
    );

    // Cancel via CLI -> Queued -> Cancelled directly.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Cancel {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Cancelled
    );

    // Show works on finished job.
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Show {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Text,
    )
    .unwrap();
}

#[test]
fn jobs_purge_is_scoped_to_current_catalog_unless_all_catalogs_is_set() {
    let dir = tempdir().unwrap();
    let shared_jobs_db = dir.path().join("shared-jobs.db");
    let (cfg_a, db_a) = write_test_config(dir.path(), "a.db", "host-test", Some(&shared_jobs_db));
    let (_cfg_b, db_b) = write_test_config(dir.path(), "b.db", "host-test", Some(&shared_jobs_db));

    let lock_a = SafetyLockDir::for_catalog_db(&db_a).unwrap();
    let lock_b = SafetyLockDir::for_catalog_db(&db_b).unwrap();
    let jdb = JobsDatabase::open_or_create(&shared_jobs_db).unwrap();

    let job_a = jdb
        .create_job(&new_job(&db_a, None, "host-test", "scan", None))
        .unwrap();
    let (att_a, g_a) = jdb.start_attempt(&job_a.job_id, 1, &lock_a).unwrap();
    jdb.finish_attempt_and_transition(
        &job_a.job_id,
        &att_a.attempt_id,
        JobState::Completed,
        None,
        Some(0),
        None,
        None,
    )
    .unwrap();
    drop(g_a);

    let job_b = jdb
        .create_job(&new_job(&db_b, None, "host-test", "scan", None))
        .unwrap();
    let (att_b, g_b) = jdb.start_attempt(&job_b.job_id, 2, &lock_b).unwrap();
    jdb.finish_attempt_and_transition(
        &job_b.job_id,
        &att_b.attempt_id,
        JobState::Completed,
        None,
        Some(0),
        None,
        None,
    )
    .unwrap();
    drop(g_b);

    // Dry-run and real purge scoped to catalog A must leave catalog B untouched.
    cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Purge {
                older_than_days: Some(0),
                keep: Some(0),
                all_catalogs: false,
                dry_run: true,
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(jdb.get_job(&job_a.job_id).unwrap().is_some());
    assert!(jdb.get_job(&job_b.job_id).unwrap().is_some());

    cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Purge {
                older_than_days: Some(0),
                keep: Some(0),
                all_catalogs: false,
                dry_run: false,
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(jdb.get_job(&job_a.job_id).unwrap().is_none());
    assert!(jdb.get_job(&job_b.job_id).unwrap().is_some());

    // Explicit --all-catalogs removes catalog B's finished job too.
    cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Purge {
                older_than_days: Some(0),
                keep: Some(0),
                all_catalogs: true,
                dry_run: false,
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(jdb.get_job(&job_b.job_id).unwrap().is_none());
}

#[test]
fn jobs_resume_and_control_enforce_catalog_host_catalog_id_and_pending_journal() {
    let dir = tempdir().unwrap();
    let shared_jobs_db = dir.path().join("shared-jobs.db");
    let (cfg_a, db_a) = write_test_config(dir.path(), "a.db", "host-a", Some(&shared_jobs_db));
    let (cfg_b, db_b) = write_test_config(dir.path(), "b.db", "host-a", Some(&shared_jobs_db));
    let cfg_other_host = dir.path().join("a-other-host.toml");
    std::fs::write(
        &cfg_other_host,
        format!(
            "[host]\nid = \"host-other\"\nname = \"Other Host\"\n\n[general]\ndb_path = \"{}\"\n\n[jobs]\ndb_path = \"{}\"\n",
            db_a.to_string_lossy().replace('\\', "/"),
            shared_jobs_db.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let cat_a = Database::create_new(&db_a).unwrap();
    let cat_a_id = cat_a.ensure_catalog_id().unwrap();
    let jdb = JobsDatabase::open_or_create(&shared_jobs_db).unwrap();
    let lock_a = SafetyLockDir::for_catalog_db(&db_a).unwrap();
    let lock_b = SafetyLockDir::for_catalog_db(&db_b).unwrap();

    // 1. Job belonging to catalog B (which does not exist on disk): A must reject resume/pause/cancel.
    let job_b = jdb
        .create_job(&new_job(&db_b, Some("cat-b-id".into()), "host-a", "backup", None))
        .unwrap();
    let (att_b, g_b) = jdb.start_attempt(&job_b.job_id, 10, &lock_b).unwrap();
    jdb.finish_attempt_and_transition(
        &job_b.job_id,
        &att_b.attempt_id,
        JobState::Blocked,
        None,
        Some(1),
        Some("offline"),
        None,
    )
    .unwrap();
    drop(g_b);

    assert!(cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job_b.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert!(cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Cancel {
                job_id: job_b.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert_eq!(
        jdb.get_job(&job_b.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );

    // Even with B's own config, resume must fail while catalog B DB does not exist.
    assert!(cmd_jobs(
        &cfg_b,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job_b.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());

    // 2. Job belonging to catalog A with mismatched host_id must be rejected.
    let job_wrong_host = jdb
        .create_job(&new_job(
            &db_a,
            Some(cat_a_id.clone()),
            "host-a",
            "verify",
            None,
        ))
        .unwrap();
    let (att_h, _g_h) = jdb
        .start_attempt(&job_wrong_host.job_id, 11, &lock_a)
        .unwrap();
    assert!(cmd_jobs(
        &cfg_other_host,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Pause {
                job_id: job_wrong_host.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert!(cmd_jobs(
        &cfg_other_host,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Cancel {
                job_id: job_wrong_host.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    jdb.finish_attempt_and_transition(
        &job_wrong_host.job_id,
        &att_h.attempt_id,
        JobState::Completed,
        None,
        Some(0),
        None,
        None,
    )
    .unwrap();

    // 3. Job with mismatched catalog_id (simulates restored/replaced catalog DB) must be rejected.
    let job_wrong_cid = jdb
        .create_job(&new_job(
            &db_a,
            Some("different-catalog-id".into()),
            "host-a",
            "verify",
            None,
        ))
        .unwrap();
    let (att_c, g_c) = jdb
        .start_attempt(&job_wrong_cid.job_id, 12, &lock_a)
        .unwrap();
    jdb.request_control(
        &job_wrong_cid.job_id,
        ControlRequest::Pause,
        Some(PauseReason::User),
    )
    .unwrap();
    jdb.finish_attempt_and_transition(
        &job_wrong_cid.job_id,
        &att_c.attempt_id,
        JobState::Paused,
        Some(PauseReason::User),
        Some(0),
        None,
        None,
    )
    .unwrap();
    drop(g_c);
    assert!(cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job_wrong_cid.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert!(cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Cancel {
                job_id: job_wrong_cid.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());

    // 4. Job with unresolved journal_pending for its op_group_id must be rejected on resume.
    let _entry_id = cat_a
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-pending-1".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: None,
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: None,
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();
    drop(cat_a);

    let job_pending = jdb
        .create_job(&new_job(
            &db_a,
            Some(cat_a_id),
            "host-a",
            "backup",
            Some("grp-pending-1"),
        ))
        .unwrap();
    let (att_p, g_p) = jdb
        .start_attempt(&job_pending.job_id, 13, &lock_a)
        .unwrap();
    jdb.finish_attempt_and_transition(
        &job_pending.job_id,
        &att_p.attempt_id,
        JobState::Blocked,
        None,
        Some(1),
        Some("pending journal"),
        None,
    )
    .unwrap();
    drop(g_p);

    let err = cmd_jobs(
        &cfg_a,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job_pending.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap_err();
    assert!(err.to_string().contains("pending journal"));
    assert_eq!(
        jdb.get_job(&job_pending.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );
}

#[test]
fn jobs_control_and_maintenance_never_mutate_foreign_sqlite_db() {
    let dir = tempdir().unwrap();
    let foreign_db = dir.path().join("foreign.sqlite");
    {
        let conn = Connection::open(&foreign_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);",
        )
        .unwrap();
    }
    let before = std::fs::read(&foreign_db).unwrap();
    let (cfg_path, _) = write_test_config(dir.path(), "catalog.db", "host-test", Some(&foreign_db));

    let cmds = vec![
        JobsArgs {
            detect_interrupted: true,
            ..default_list_args()
        },
        JobsArgs {
            subcommand: Some(JobsSubcommand::Cancel {
                job_id: "any-id".into(),
            }),
            ..default_list_args()
        },
        JobsArgs {
            subcommand: Some(JobsSubcommand::Pause {
                job_id: "any-id".into(),
            }),
            ..default_list_args()
        },
        JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: "any-id".into(),
            }),
            ..default_list_args()
        },
        JobsArgs {
            subcommand: Some(JobsSubcommand::Purge {
                older_than_days: Some(0),
                keep: Some(0),
                all_catalogs: false,
                dry_run: false,
            }),
            ..default_list_args()
        },
    ];

    for args in &cmds {
        assert!(cmd_jobs(&cfg_path, args, OutputFormat::Json).is_err());
    }

    let after = std::fs::read(&foreign_db).unwrap();
    assert_eq!(before, after);
    let mode: String = Connection::open(&foreign_db)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "delete");
}

#[test]
fn jobs_list_validates_state_before_detect_interrupted() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path(), "catalog.db", "host-test", None);
    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    let job = jdb
        .create_job(&new_job(&db_path, None, "host-test", "verify", None))
        .unwrap();
    let (_att, guard) = jdb.start_attempt(&job.job_id, 999, &lock_dir).unwrap();
    drop(guard); // Released lock so detect_interrupted WOULD mark it interrupted if run.

    let err = cmd_jobs(
        &cfg_path,
        &JobsArgs {
            detect_interrupted: true,
            state: vec!["invalid_state".into()],
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown job state"));
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Running
    );
}

#[test]
fn jobs_purge_rejects_overflowing_older_than_days_without_panic() {
    let dir = tempdir().unwrap();
    let (cfg_path, _db_path) = write_test_config(dir.path(), "catalog.db", "host-test", None);

    let err = cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Purge {
                older_than_days: Some(u32::MAX),
                keep: Some(0),
                all_catalogs: false,
                dry_run: true,
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap_err();
    assert!(err.to_string().contains("overflow") || err.to_string().contains("range"));
}

#[test]
fn jobs_resume_rejects_missing_catalog_id_on_job_or_catalog() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path(), "catalog.db", "host-test", None);
    let _cat_db = Database::create_new(&db_path).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    for bad_cid in [None, Some(String::new()), Some("   ".to_string())] {
        let job = jdb
            .create_job(&new_job(&db_path, bad_cid, "host-test", "backup", None))
            .unwrap();
        let (att, guard) = jdb.start_attempt(&job.job_id, 100, &lock_dir).unwrap();
        jdb.finish_attempt_and_transition(
            &job.job_id,
            &att.attempt_id,
            JobState::Blocked,
            None,
            Some(1),
            Some("offline"),
            None,
        )
        .unwrap();
        drop(guard);

        let err = cmd_jobs(
            &cfg_path,
            &JobsArgs {
                subcommand: Some(JobsSubcommand::Resume {
                    job_id: job.job_id.clone(),
                }),
                ..default_list_args()
            },
            OutputFormat::Json,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("catalog_id"),
            "unexpected error: {err}"
        );
        assert_eq!(
            jdb.get_job(&job.job_id).unwrap().unwrap().state,
            JobState::Blocked
        );
    }
}

#[test]
fn jobs_resume_validates_declared_storage_config_mount_probe_and_volume_id() {
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{
        AccessMode, BackupMode, MediaType, StorageStatus, StorageTier,
    };

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let storage_root = dir.path().join("vault_disk");
    std::fs::create_dir_all(&storage_root).unwrap();
    std::fs::write(storage_root.join(".wing-volume-id"), "vol-expected-001\n").unwrap();

    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_body = format!(
        r#"[host]
id = "host-test"
name = "Test Host"

[general]
db_path = "{}"

[[storages]]
id = "vault_disk"
root = "{}"
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
volume_id = "vol-expected-001"
"#,
        db_path.to_string_lossy().replace('\\', "/"),
        storage_root.to_string_lossy().replace('\\', "/")
    );
    std::fs::write(&cfg_path, toml_body).unwrap();

    let cat_db = Database::create_new(&db_path).unwrap();
    let catalog_id = cat_db.ensure_catalog_id().unwrap();
    cat_db.upsert_host("host-test", "Test Host", "windows").unwrap();
    let st_cfg = StorageConfig {
        id: "vault_disk".into(),
        root: storage_root.clone(),
        media: MediaType::Ssd,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: Some("vol-expected-001".into()),
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    cat_db
        .upsert_storage(&st_cfg, "host-test", StorageStatus::Online)
        .unwrap();
    drop(cat_db);

    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    // 1. Declared storage missing from config must be rejected and stay Blocked.
    let missing_job = jdb
        .create_job(&NewJobInput {
            catalog_path: canonical_catalog_path_string(&db_path),
            catalog_id: Some(catalog_id.clone()),
            host_id: "host-test".into(),
            op_type: "backup".into(),
            op_group_id: None,
            args_json: r#"{"schema_version":1,"argv":["backup"]}"#.into(),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![JobResourceSpec {
                kind: ResourceKind::Storage,
                id: "removed_disk".into(),
                mode: LockMode::Exclusive,
            }],
        })
        .unwrap();
    let (att_m, g_m) = jdb
        .start_attempt(&missing_job.job_id, 200, &lock_dir)
        .unwrap();
    jdb.finish_attempt_and_transition(
        &missing_job.job_id,
        &att_m.attempt_id,
        JobState::Blocked,
        None,
        Some(1),
        Some("missing"),
        None,
    )
    .unwrap();
    drop(g_m);
    assert!(cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: missing_job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert_eq!(
        jdb.get_job(&missing_job.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );

    // 2. Job targeting configured storage `vault_disk`.
    let job = jdb
        .create_job(&NewJobInput {
            catalog_path: canonical_catalog_path_string(&db_path),
            catalog_id: Some(catalog_id),
            host_id: "host-test".into(),
            op_type: "backup".into(),
            op_group_id: None,
            args_json: r#"{"schema_version":1,"argv":["backup"]}"#.into(),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![JobResourceSpec {
                kind: ResourceKind::Storage,
                id: "vault_disk".into(),
                mode: LockMode::Exclusive,
            }],
        })
        .unwrap();
    let (att, g) = jdb.start_attempt(&job.job_id, 201, &lock_dir).unwrap();
    jdb.finish_attempt_and_transition(
        &job.job_id,
        &att.attempt_id,
        JobState::Blocked,
        None,
        Some(1),
        Some("offline"),
        None,
    )
    .unwrap();
    drop(g);

    // 2a. Volume ID mismatch must be rejected and stay Blocked.
    std::fs::write(storage_root.join(".wing-volume-id"), "vol-wrong-999\n").unwrap();
    assert!(cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );

    // 2b. Offline (missing root directory) must be rejected and stay Blocked.
    std::fs::remove_dir_all(&storage_root).unwrap();
    assert!(cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json
    )
    .is_err());
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );

    // 2c. Online + matching volume_id succeeds and transitions Blocked -> Queued.
    std::fs::create_dir_all(&storage_root).unwrap();
    std::fs::write(storage_root.join(".wing-volume-id"), "vol-expected-001\n").unwrap();
    cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Queued
    );
}

#[test]
fn jobs_resume_rejects_non_resumable_args_json_without_requeueing() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path) = write_test_config(dir.path(), "catalog.db", "host-test", None);
    let cat_db = Database::create_new(&db_path).unwrap();
    let catalog_id = cat_db.ensure_catalog_id().unwrap();
    drop(cat_db);

    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    let job = jdb
        .create_job(&NewJobInput {
            catalog_path: canonical_catalog_path_string(&db_path),
            catalog_id: Some(catalog_id),
            host_id: "host-test".into(),
            op_type: "scan".into(),
            op_group_id: None,
            args_json: r#"{"storage":"ssd_hot","full":false}"#.into(),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Auto,
            resources: vec![JobResourceSpec {
                kind: ResourceKind::Catalog,
                id: "catalog".into(),
                mode: LockMode::Shared,
            }],
        })
        .unwrap();
    assert!(!job.resumable);
    let (att, g) = jdb.start_attempt(&job.job_id, 999, &lock_dir).unwrap();
    jdb.request_control(&job.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    jdb.finish_attempt_and_transition(
        &job.job_id,
        &att.attempt_id,
        JobState::Paused,
        Some(PauseReason::User),
        Some(0),
        Some("paused by user"),
        None,
    )
    .unwrap();
    drop(g);

    let err = cmd_jobs(
        &cfg_path,
        &JobsArgs {
            subcommand: Some(JobsSubcommand::Resume {
                job_id: job.job_id.clone(),
            }),
            ..default_list_args()
        },
        OutputFormat::Json,
    )
    .expect_err("non-resumable job must be rejected on resume");
    assert!(
        err.to_string().contains("resumable"),
        "unexpected error: {err}"
    );
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Paused
    );
}
