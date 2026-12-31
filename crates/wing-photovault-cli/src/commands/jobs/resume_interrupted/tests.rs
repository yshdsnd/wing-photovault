use super::*;
use std::path::PathBuf;
use tempfile::tempdir;
use wing_photovault_db::{
    JobPriority, JobResourceSpec, JournalEntryInput, JournalOpType, JournalState, NewJobInput,
};

fn seed_vault(dir: &Path, with_volume_id: bool) -> (PathBuf, PathBuf, PathBuf) {
    let db_path = dir.join("catalog.db");
    let cfg_path = dir.join("wing-photovault.toml");
    let storage_root = dir.join("ssd_hot");
    std::fs::create_dir_all(&storage_root).unwrap();
    if with_volume_id {
        std::fs::write(storage_root.join(".wing-volume-id"), "vol-001\n").unwrap();
    }
    let toml_body = format!(
        "[host]\nid = \"host-rec\"\nname = \"Recovery Test\"\n\n[general]\ndb_path = \"{}\"\n\n[[storages]]\nid = \"ssd_hot\"\nroot = \"{}\"\nmedia = \"ssd\"\ntier = \"hot\"\naccess_mode = \"managed\"\nbackup_mode = \"none\"\n{}\n",
        db_path.to_string_lossy().replace('\\', "/"),
        storage_root.to_string_lossy().replace('\\', "/"),
        if with_volume_id {
            "volume_id = \"vol-001\""
        } else {
            ""
        }
    );
    std::fs::write(&cfg_path, toml_body).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let cat_db = Database::create_new(&db_path).unwrap();
    let _ = cat_db.ensure_catalog_id().unwrap();
    cat_db
        .upsert_host(&cfg.host.id, &cfg.host.name, std::env::consts::OS)
        .unwrap();
    for st in &cfg.storages {
        cat_db
            .upsert_storage(st, &cfg.host.id, wing_photovault_core::model::StorageStatus::Online)
            .unwrap();
        if let Some(vid) = st.volume_id.as_deref() {
            cat_db.register_storage_volume_id(&st.id, vid).unwrap();
        }
    }
    drop(cat_db);
    (cfg_path, db_path, storage_root)
}

#[allow(clippy::too_many_arguments)]
fn create_dead_live_job(
    jdb: &JobsDatabase,
    db_path: &Path,
    catalog_id: &str,
    lock_dir: &SafetyLockDir,
    op_type: &str,
    resume_policy: ResumePolicy,
    args_json: &str,
    op_group_id: Option<&str>,
) -> JobRecord {
    let job = jdb
        .create_job(&NewJobInput {
            catalog_path: canonical_catalog_path_string(db_path),
            catalog_id: Some(catalog_id.to_string()),
            host_id: "host-rec".to_string(),
            op_type: op_type.to_string(),
            op_group_id: op_group_id.map(str::to_string),
            args_json: args_json.to_string(),
            priority: JobPriority::Normal,
            resume_policy,
            resources: vec![
                JobResourceSpec {
                    kind: ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: LockMode::Shared,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: "ssd_hot".to_string(),
                    mode: LockMode::Shared,
                },
            ],
        })
        .unwrap();
    let (_att, guard) = jdb.start_attempt(&job.job_id, 4242, lock_dir).unwrap();
    // Simulate process crash: release attempt lock without finishing the attempt.
    drop(guard);
    job
}

#[test]
fn resume_interrupted_dry_run_is_pure_and_missing_jobs_db_is_not_created() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, _) = seed_vault(dir.path(), false);
    let cfg = Config::load(&cfg_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    assert!(!jobs_db_path.exists());

    let empty = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, true, false).unwrap();
    assert_eq!(empty.detected_interrupted, 0);
    assert!(!jobs_db_path.exists());

    let cat_id = Database::open_read_only(&db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();
    let dead_scan = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "scan",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#,
        None,
    );

    let rep = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, true, false).unwrap();
    assert_eq!(rep.detected_interrupted, 1);
    assert_eq!(rep.recovered_and_queued, 1);
    assert_eq!(rep.items[0].disposition, "would_requeue");
    // Dry-run MUST leave jobs.db untouched (`running`).
    assert_eq!(
        jdb.get_job(&dead_scan.job_id).unwrap().unwrap().state,
        JobState::Running
    );
}

#[test]
fn resume_interrupted_enforces_policy_allowlist_args_catalog_and_storage_checks() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, storage_root) = seed_vault(dir.path(), true);
    let cfg = Config::load(&cfg_path).unwrap();
    let cat_id = Database::open_read_only(&db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    // 1. Healthy scan -> Queued
    let ok_scan = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "scan",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#,
        None,
    );
    // 2. import (Manual) -> Blocked MANUAL_RESUME_REQUIRED
    let manual_import = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "import",
        ResumePolicy::Manual,
        r#"{"schema_version":1,"argv":["import","/tmp/card","--to=ssd_hot"]}"#,
        None,
    );
    // 3. move (Auto requested but not in Stage 1 allowlist) -> Blocked AUTO_RESUME_UNSUPPORTED
    let unsupported_move = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "move",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["move","ssd_hot","hdd"]}"#,
        None,
    );
    // 4. Non-resumable args -> Blocked NON_RESUMABLE_ARGS
    let bad_args = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "verify",
        ResumePolicy::Auto,
        r#"{"storage":"ssd_hot"}"#,
        None,
    );
    // 5. Wrong catalog_id -> Blocked CATALOG_MISMATCH
    let wrong_cat = create_dead_live_job(
        &jdb,
        &db_path,
        "different-catalog-id",
        &lock_dir,
        "verify",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["verify","ssd_hot"]}"#,
        None,
    );

    let rep = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true).unwrap();
    assert_eq!(rep.detected_interrupted, 5);
    assert_eq!(rep.recovered_and_queued, 1);
    assert_eq!(rep.blocked, 4);

    let by_id = |id: &str| rep.items.iter().find(|i| i.job_id == id).unwrap();
    assert_eq!(by_id(&ok_scan.job_id).next_state, "queued");
    assert_eq!(
        by_id(&manual_import.job_id).error_code.as_deref(),
        Some("MANUAL_RESUME_REQUIRED")
    );
    assert_eq!(
        by_id(&unsupported_move.job_id).error_code.as_deref(),
        Some("AUTO_RESUME_UNSUPPORTED")
    );
    assert_eq!(
        by_id(&bad_args.job_id).error_code.as_deref(),
        Some("NON_RESUMABLE_ARGS")
    );
    assert_eq!(
        by_id(&wrong_cat.job_id).error_code.as_deref(),
        Some("CATALOG_MISMATCH")
    );

    // 6. Wrong volume_id -> Blocked STORAGE_UNAVAILABLE
    std::fs::write(storage_root.join(".wing-volume-id"), "wrong-vol\n").unwrap();
    let vol_mismatch = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "backup",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["backup","--to=ssd_hot"]}"#,
        None,
    );
    let rep_vol = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true).unwrap();
    assert_eq!(rep_vol.blocked, 1);
    assert_eq!(
        rep_vol
            .items
            .iter()
            .find(|i| i.job_id == vol_mismatch.job_id)
            .unwrap()
            .error_code
            .as_deref(),
        Some("STORAGE_UNAVAILABLE")
    );
}

#[test]
fn resume_interrupted_reconciles_matching_op_group_journal_only() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, storage_root) = seed_vault(dir.path(), false);
    let cfg = Config::load(&cfg_path).unwrap();
    let src_data = b"backup-src";
    std::fs::write(storage_root.join("a.jpg"), src_data).unwrap();
    let src_hash = blake3::hash(src_data).to_hex().to_string();
    let cat_db = Database::open(&db_path).unwrap();
    let cat_id = cat_db.catalog_id().unwrap().unwrap();
    let _ = cat_db.insert_journal_entry(&JournalEntryInput {
        op_group_id: "grp-target".to_string(),
        op_type: JournalOpType::Backup,
        state: JournalState::Planned,
        host_id: Some("host-rec".to_string()),
        asset_id: None,
        file_id: None,
        src_storage_id: Some("ssd_hot".to_string()),
        src_rel_path: Some("a.jpg".to_string()),
        dst_storage_id: Some("ssd_hot".to_string()),
        dst_rel_path: Some("b.jpg".to_string()),
        expected_algo: Some("blake3".to_string()),
        expected_hash: Some(src_hash),
        actual_hash: None,
        byte_size: Some(src_data.len() as i64),
        error_message: None,
    });
    let other_id = cat_db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-other".to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host-rec".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("c.jpg".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("d.jpg".to_string()),
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();
    let held_id = cat_db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-held".to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host-rec".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("missing-src.jpg".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("held-dst.jpg".to_string()),
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();
    drop(cat_db);

    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();
    let backup_job = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "backup",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["backup","--to=ssd_hot"]}"#,
        Some("grp-target"),
    );
    let held_job = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "backup",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["backup","--to=ssd_hot"]}"#,
        Some("grp-held"),
    );

    let rep = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true).unwrap();
    assert_eq!(rep.recovered_and_queued, 1);
    assert_eq!(rep.blocked, 1);
    assert_eq!(
        jdb.get_job(&backup_job.job_id).unwrap().unwrap().state,
        JobState::Queued
    );
    let held_after = jdb.get_job(&held_job.job_id).unwrap().unwrap();
    assert_eq!(held_after.state, JobState::Blocked);
    assert_eq!(held_after.error_code.as_deref(), Some("PENDING_JOURNAL"));

    let cat_ro = Database::open_read_only(&db_path).unwrap();
    assert_eq!(cat_ro.count_pending_journal_for_group("grp-target").unwrap(), 0);
    assert_eq!(
        cat_ro.get_journal_entry(other_id).unwrap().unwrap().state,
        "planned",
        "unrelated op_group_id journal entry must remain untouched"
    );
    assert_eq!(
        cat_ro.get_journal_entry(held_id).unwrap().unwrap().state,
        "planned",
        "unverified held journal entry must remain planned"
    );
}

#[test]
fn resume_interrupted_blocks_cancel_and_user_pause_and_allows_preempted_pause() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, _) = seed_vault(dir.path(), false);
    let cfg = Config::load(&cfg_path).unwrap();
    let cat_id = Database::open_read_only(&db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    let make_live = |op_type: &str, args: &str| {
        let j = jdb
            .create_job(&NewJobInput {
                catalog_path: canonical_catalog_path_string(&db_path),
                catalog_id: Some(cat_id.clone()),
                host_id: "host-rec".to_string(),
                op_type: op_type.to_string(),
                op_group_id: None,
                args_json: args.to_string(),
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
            .unwrap();
        let (_att, guard) = jdb.start_attempt(&j.job_id, 7777, &lock_dir).unwrap();
        (j, guard)
    };

    // Case A: Direct dry-run & real run on dead Cancelling / user-Pausing / preempted-Pausing
    let (cancel_a, guard_ca) =
        make_live("scan", r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#);
    jdb.request_control(&cancel_a.job_id, ControlRequest::Cancel, None)
        .unwrap();
    drop(guard_ca);

    let (pause_a, guard_pa) =
        make_live("verify", r#"{"schema_version":1,"argv":["verify","ssd_hot"]}"#);
    jdb.request_control(
        &pause_a.job_id,
        ControlRequest::Pause,
        Some(PauseReason::User),
    )
    .unwrap();
    drop(guard_pa);

    let (preempt_a, guard_ppa) =
        make_live("scan", r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#);
    jdb.request_control(
        &preempt_a.job_id,
        ControlRequest::Pause,
        Some(PauseReason::Preempted),
    )
    .unwrap();
    drop(guard_ppa);

    let dry = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, true, false).unwrap();
    assert_eq!(dry.recovered_and_queued, 1);
    assert_eq!(dry.blocked, 2);
    fn find_item<'a>(rep: &'a ResumeInterruptedReport, id: &str) -> &'a ResumeInterruptedItem {
        rep.items.iter().find(|i| i.job_id == id).unwrap()
    }
    assert_eq!(
        find_item(&dry, &cancel_a.job_id).error_code.as_deref(),
        Some("CANCEL_REQUESTED")
    );
    assert_eq!(
        find_item(&dry, &pause_a.job_id).error_code.as_deref(),
        Some("USER_PAUSE_REQUESTED")
    );
    assert_eq!(find_item(&dry, &preempt_a.job_id).next_state, "queued");

    let real = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true).unwrap();
    assert_eq!(real.recovered_and_queued, 1);
    assert_eq!(real.blocked, 2);
    assert_eq!(
        jdb.get_job(&cancel_a.job_id).unwrap().unwrap().error_code.as_deref(),
        Some("CANCEL_REQUESTED")
    );
    assert_eq!(
        jdb.get_job(&pause_a.job_id).unwrap().unwrap().error_code.as_deref(),
        Some("USER_PAUSE_REQUESTED")
    );
    assert_eq!(
        jdb.get_job(&preempt_a.job_id).unwrap().unwrap().state,
        JobState::Queued
    );

    // Case B: detect_interrupted_jobs runs BEFORE run_resume_interrupted
    let (cancel_b, guard_cb) =
        make_live("scan", r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#);
    jdb.request_control(&cancel_b.job_id, ControlRequest::Cancel, None)
        .unwrap();
    drop(guard_cb);

    let (pause_b, guard_pb) =
        make_live("verify", r#"{"schema_version":1,"argv":["verify","ssd_hot"]}"#);
    jdb.request_control(
        &pause_b.job_id,
        ControlRequest::Pause,
        Some(PauseReason::User),
    )
    .unwrap();
    drop(guard_pb);

    let (preempt_b, guard_ppb) =
        make_live("scan", r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#);
    jdb.request_control(
        &preempt_b.job_id,
        ControlRequest::Pause,
        Some(PauseReason::Preempted),
    )
    .unwrap();
    drop(guard_ppb);

    let cat_str = canonical_catalog_path_string(&db_path);
    let detected = jdb
        .detect_interrupted_jobs(&cat_str, "host-rec", &lock_dir)
        .unwrap();
    assert_eq!(detected.len(), 3);

    let real_b = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true).unwrap();
    assert_eq!(real_b.detected_interrupted, 0);
    assert_eq!(real_b.recovered_and_queued, 1);
    assert_eq!(real_b.blocked, 2);
    assert_eq!(
        jdb.get_job(&cancel_b.job_id).unwrap().unwrap().error_code.as_deref(),
        Some("CANCEL_REQUESTED")
    );
    assert_eq!(
        jdb.get_job(&pause_b.job_id).unwrap().unwrap().error_code.as_deref(),
        Some("USER_PAUSE_REQUESTED")
    );
    assert_eq!(
        jdb.get_job(&preempt_b.job_id).unwrap().unwrap().state,
        JobState::Queued
    );
}

#[test]
fn evaluate_and_recover_revalidates_catalog_id_after_db_swap_under_lock() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, storage_root) = seed_vault(dir.path(), false);
    let cfg = Config::load(&cfg_path).unwrap();
    let src_data = b"toctou-src";
    std::fs::write(storage_root.join("a.jpg"), src_data).unwrap();
    let src_hash = blake3::hash(src_data).to_hex().to_string();

    let cat_db = Database::open(&db_path).unwrap();
    let orig_cat_id = cat_db.catalog_id().unwrap().unwrap();
    cat_db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-swap".to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host-rec".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("a.jpg".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("b.jpg".to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(src_hash.clone()),
            actual_hash: None,
            byte_size: Some(src_data.len() as i64),
            error_message: None,
        })
        .unwrap();
    drop(cat_db);

    // Prepare a foreign DB with a different catalog_id containing the same op_group_id row.
    let foreign_db_path = dir.path().join("foreign.db");
    let foreign_db = Database::create_new(&foreign_db_path).unwrap();
    let _ = foreign_db.ensure_catalog_id().unwrap();
    foreign_db
        .upsert_host(&cfg.host.id, &cfg.host.name, std::env::consts::OS)
        .unwrap();
    for st in &cfg.storages {
        foreign_db
            .upsert_storage(st, &cfg.host.id, wing_photovault_core::model::StorageStatus::Online)
            .unwrap();
    }
    let foreign_jid = foreign_db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-swap".to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host-rec".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("a.jpg".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("b.jpg".to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(src_hash),
            actual_hash: None,
            byte_size: Some(src_data.len() as i64),
            error_message: None,
        })
        .unwrap();
    drop(foreign_db);

    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();
    let job = create_dead_live_job(
        &jdb,
        &db_path,
        &orig_cat_id,
        &lock_dir,
        "backup",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["backup","--to=ssd_hot"]}"#,
        Some("grp-swap"),
    );

    let orig_backup_path = dir.path().join("orig_backup.db");
    let outcome = evaluate_and_recover_job_with_hook(
        &cfg,
        &lock_dir,
        &job,
        false,
        Some(&|| {
            std::fs::rename(&db_path, &orig_backup_path).unwrap();
            std::fs::rename(&foreign_db_path, &db_path).unwrap();
        }),
    );
    match outcome {
        RecoveryCheckOutcome::Block { code, .. } => assert_eq!(code, "CATALOG_MISMATCH"),
        RecoveryCheckOutcome::Ready => panic!("swapped catalog must fail closed with CATALOG_MISMATCH"),
    }

    let swapped_ro = Database::open_read_only(&db_path).unwrap();
    assert_eq!(
        swapped_ro.get_journal_entry(foreign_jid).unwrap().unwrap().state,
        "planned",
        "swapped foreign catalog journal row must remain untouched"
    );
}

#[test]
fn resume_interrupted_propagates_non_conflict_recovery_attempt_error() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, _) = seed_vault(dir.path(), false);
    let cfg = Config::load(&cfg_path).unwrap();
    let cat_id = Database::open_read_only(&db_path)
        .unwrap()
        .catalog_id()
        .unwrap()
        .unwrap();
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();

    let job = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "scan",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["scan","ssd_hot"]}"#,
        None,
    );
    // Transition to Interrupted first so run_resume_interrupted reaches try_start_recovery_attempt.
    let cat_str = canonical_catalog_path_string(&db_path);
    let detected = jdb
        .detect_interrupted_jobs(&cat_str, "host-rec", &lock_dir)
        .unwrap();
    assert_eq!(detected, vec![job.job_id.clone()]);
    drop(jdb);

    // Replace the lock directory with a regular file to force attempt lock creation failure.
    let lock_path = lock_dir.path().to_path_buf();
    std::fs::remove_dir_all(&lock_path).unwrap();
    std::fs::write(&lock_path, b"not-a-directory").unwrap();

    let err = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true)
        .expect_err("lock acquisition failure must propagate as Err instead of skipping");
    assert!(
        err.to_string().contains("attempt lock"),
        "unexpected error: {err}"
    );
}

#[test]
fn resume_interrupted_blocks_when_journal_pending_row_is_missing_for_open_history() {
    let dir = tempdir().unwrap();
    let (cfg_path, db_path, storage_root) = seed_vault(dir.path(), false);
    let cfg = Config::load(&cfg_path).unwrap();
    let cat_db = Database::open(&db_path).unwrap();
    let cat_id = cat_db.catalog_id().unwrap().unwrap();

    // Case 1: open `planned` journal_history row whose journal_pending row was deleted.
    let held_id = cat_db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-held".to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host-rec".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("missing-src.jpg".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("held-dst.jpg".to_string()),
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();
    drop(cat_db);
    let raw_conn = rusqlite::Connection::open(&db_path).unwrap();
    raw_conn
        .execute(
            "DELETE FROM journal_pending WHERE id = ?1",
            rusqlite::params![held_id],
        )
        .unwrap();
    drop(raw_conn);

    // Case 2: recoverable entry whose journal_pending row disappears between ro-check and lock.
    let cat_db = Database::open(&db_path).unwrap();
    let src_data = b"race-pending-src";
    std::fs::write(storage_root.join("race.jpg"), src_data).unwrap();
    let src_hash = blake3::hash(src_data).to_hex().to_string();
    let race_id = cat_db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "grp-race".to_string(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host-rec".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".to_string()),
            src_rel_path: Some("race.jpg".to_string()),
            dst_storage_id: Some("ssd_hot".to_string()),
            dst_rel_path: Some("race_dst.jpg".to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(src_hash),
            actual_hash: None,
            byte_size: Some(src_data.len() as i64),
            error_message: None,
        })
        .unwrap();
    drop(cat_db);

    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();
    let jobs_db_path = JobsDatabase::default_path_for_catalog(&db_path);
    let jdb = JobsDatabase::open_or_create(&jobs_db_path).unwrap();
    let held_job = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "backup",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["backup","--to=ssd_hot"]}"#,
        Some("grp-held"),
    );

    // Dry-run must block grp-held with PENDING_JOURNAL and leave jobs.db untouched.
    let dry = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, true, false).unwrap();
    assert_eq!(dry.recovered_and_queued, 0);
    assert_eq!(dry.blocked, 1);
    assert_eq!(dry.items[0].error_code.as_deref(), Some("PENDING_JOURNAL"));
    assert_eq!(
        jdb.get_job(&held_job.job_id).unwrap().unwrap().state,
        JobState::Running
    );

    // Real run must block grp-held with PENDING_JOURNAL.
    let real = run_resume_interrupted(&cfg_path, &cfg, &jobs_db_path, false, true).unwrap();
    assert_eq!(real.recovered_and_queued, 0);
    assert_eq!(real.blocked, 1);
    let held_after = jdb.get_job(&held_job.job_id).unwrap().unwrap();
    assert_eq!(held_after.state, JobState::Blocked);
    assert_eq!(held_after.error_code.as_deref(), Some("PENDING_JOURNAL"));

    // Locked-write re-check must also catch journal_pending disappearing after ro-check.
    let race_job = create_dead_live_job(
        &jdb,
        &db_path,
        &cat_id,
        &lock_dir,
        "backup",
        ResumePolicy::Auto,
        r#"{"schema_version":1,"argv":["backup","--to=ssd_hot"]}"#,
        Some("grp-race"),
    );
    let outcome = evaluate_and_recover_job_with_hook(
        &cfg,
        &lock_dir,
        &race_job,
        false,
        Some(&|| {
            let raw_conn = rusqlite::Connection::open(&db_path).unwrap();
            raw_conn
                .execute(
                    "DELETE FROM journal_pending WHERE id = ?1",
                    rusqlite::params![race_id],
                )
                .unwrap();
        }),
    );
    match outcome {
        RecoveryCheckOutcome::Block { code, reason } => {
            assert_eq!(code, "PENDING_JOURNAL");
            assert!(
                reason.contains("only_in_history"),
                "expected mismatch details, got: {reason}"
            );
        }
        RecoveryCheckOutcome::Ready => {
            panic!("missing journal_pending row must block recovery with PENDING_JOURNAL")
        }
    }
}
