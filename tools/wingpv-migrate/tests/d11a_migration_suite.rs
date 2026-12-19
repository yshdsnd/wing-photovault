use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection};
use wing_photovault_db::repo::{MetadataField, CatalogStore};
use wing_photovault_migrate::domains::{
    default_domains, ConvertContext, DomainStatus, MigrationDomain, VerifyContext,
};
use wing_photovault_migrate::fixtures::{create_empty_canonical_v10, populate_boundary_v10};
use wing_photovault_migrate::{
    fingerprint_source, migrate_v10_to_v11, migrate_with_domains, MigrationErrorKind,
    MigrationHooks, MigrationOptions, MigrationStage,
};

fn build_boundary_fixture(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let conn = create_empty_canonical_v10(&path).unwrap();
    populate_boundary_v10(&conn).unwrap();
    conn.close().unwrap();
    path
}

#[test]
fn d3_to_d10a_boundary_migration_and_v11_verification() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10.db");
    let dst = dir.path().join("v11.db");

    let fp_before = fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap();
    let progress_stages = Arc::new(Mutex::new(Vec::new()));
    let progress_clone = Arc::clone(&progress_stages);
    let mut hooks = MigrationHooks {
        progress: Some(Box::new(move |ev| {
            progress_clone.lock().unwrap().push(ev.stage);
        })),
        ..Default::default()
    };

    let report = migrate_v10_to_v11(&MigrationOptions::new(&src, &dst), &mut hooks).unwrap();
    assert!(report.output_published);
    assert!(!report.switch_eligible);
    assert!(report.output_bytes.unwrap() > 0);
    assert!(report.output_blake3.is_some());
    let stages = progress_stages.lock().unwrap();
    assert!(stages.contains(&MigrationStage::PreflightPaths));
    assert!(stages.contains(&MigrationStage::FinalizeAndPublish));
    drop(stages);

    // Source must be byte-for-byte identical with zero sidecars created.
    let fp_after = fingerprint_source(&src, MigrationStage::FinalizeAndPublish).unwrap();
    assert_eq!(fp_before, fp_after);
    assert!(!fp_after.wal.exists);
    assert!(!fp_after.shm.exists);
    assert!(!fp_after.journal.exists);

    // Inspect migrated v11 database through both raw SQL and product CatalogStore.
    CatalogStore::validate_candidate(&dst).unwrap();
    let v11 = CatalogStore::open_snapshot_read_only(&dst).unwrap();
    assert_eq!(v11.schema_version().unwrap(), 11);
    assert_eq!(v11.catalog_generation().unwrap(), 7);
    assert!(v11.integrity_check().unwrap().is_empty());
    assert!(v11.foreign_key_check().unwrap().is_empty());

    // D5 checks via CatalogStore API
    assert_eq!(v11.get_chosen_content(100).unwrap(), Some(10)); // RAW wins over JPEG
    assert_eq!(v11.get_chosen_content(101).unwrap(), Some(12));
    assert_eq!(v11.get_chosen_content(102).unwrap(), Some(13));
    assert_eq!(v11.get_chosen_content(103).unwrap(), None);

    // Asset 101: manual lens_model + explicit NULL camera_serial recorded as legacy overrides
    let ov101 = v11.list_metadata_overrides(101).unwrap();
    assert!(ov101
        .iter()
        .any(|o| o.field == MetadataField::LensModel.as_str() && o.origin == "legacy"));
    assert!(ov101
        .iter()
        .any(|o| o.field == MetadataField::CameraSerial.as_str()
            && o.origin == "legacy"
            && o.value_json == "null"));

    // Asset 102: 1-second capture diff recorded as legacy capture override
    let ov102 = v11.list_metadata_overrides(102).unwrap();
    assert!(ov102
        .iter()
        .any(|o| o.field == MetadataField::Capture.as_str() && o.origin == "legacy"));

    // D6 product read APIs succeed on migrated DB
    let status = v11.status(None).unwrap();
    assert_eq!(status.total_assets, 4);
    assert_eq!(status.total_contents, 5);
    let _stats = v11.stats(None).unwrap();
    let _cov = v11.storage_coverage_matrix().unwrap();
    drop(v11);

    // Direct SQL boundary assertions on v11 output
    let conn = Connection::open(&dst).unwrap();

    // D3a: BINARY ascending storage_key assignment ('A_ssd'=1, 'b_nas'=2, 'z_retired'=3)
    let storages: Vec<(i64, String, i64)> = conn
        .prepare("SELECT storage_key, id, retired FROM storage_config ORDER BY storage_key ASC")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        storages,
        vec![
            (1, "A_ssd".to_string(), 0),
            (2, "b_nas".to_string(), 0),
            (3, "z_retired".to_string(), 1),
        ]
    );
    let probes: i64 = conn
        .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
        .unwrap();
    assert_eq!(probes, 0);

    // D3b & D5: offset adoption (+09:00 -> 540, +00:00 -> 0, 1-sec diff -> NULL, absent -> NULL)
    let offsets: Vec<(i64, Option<i32>, Option<String>)> = conn
        .prepare("SELECT id, captured_offset_minutes, captured_at FROM assets ORDER BY id ASC")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        offsets,
        vec![
            (100, Some(540), Some("2025-03-01T10:20:30".to_string())),
            (101, Some(0), Some("2025-03-02T00:00:00".to_string())),
            (102, None, Some("2004-11-12T21:14:34".to_string())),
            (103, None, None),
        ]
    );

    // D4: file 31 NULL asset_id preserved (never copied from file 30)
    let file31_asset: Option<i64> = conn
        .query_row("SELECT asset_id FROM files WHERE id = 31", [], |r| r.get(0))
        .unwrap();
    assert_eq!(file31_asset, None);

    // D2: sqlite_sequence high-water marks preserved
    let asset_seq: i64 = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'assets'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let file_seq: i64 = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'files'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let journal_seq: i64 = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'journal_history'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(asset_seq, 500);
    assert_eq!(file_seq, 999);
    assert_eq!(journal_seq, 777);

    // D6: summary_cache discarded
    let cache_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM summary_cache", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cache_cnt, 0);
}

#[test]
fn d9_retention_rows_migrate_and_custom_domain_extensibility() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10_with_trash.db");
    {
        let conn = Connection::open(&src).unwrap();
        conn.execute(
            "INSERT INTO trash_records (id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role, trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy, status, trashed_at)
             VALUES (1, 30, 100, 10, 'A_ssd', '2025/IMG_0001.CR3', 'original', '.wing-photovault-trash/1', 'blake3', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 30000000, 'user', 0, 'trashed', '2025-03-05T00:00:00+00:00')",
            [],
        )
        .unwrap();
    }

    let dst = dir.path().join("v11_trash.db");
    let fp_before = fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap();
    migrate_v10_to_v11(&MigrationOptions::new(&src, &dst), &mut MigrationHooks::default()).unwrap();
    let db = Connection::open(&dst).unwrap();
    let event: (String, i64, String) = db.query_row(
        "SELECT kind,legacy_id,observation FROM retention_history JOIN retained USING(event_id)",
        [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!(event, ("trash".into(), 1, "unknown".into()));
    assert_eq!(
        fp_before,
        fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap()
    );

    // Also prove custom domains can be plugged into `migrate_with_domains` cleanly.
    struct ExtraCheckDomain;
    impl MigrationDomain for ExtraCheckDomain {
        fn id(&self) -> &'static str {
            "custom_check"
        }
        fn label(&self) -> &'static str {
            "Custom Test Extension Domain"
        }
        fn status(&self) -> DomainStatus {
            DomainStatus::Implemented
        }
        fn convert(&self, _ctx: &mut ConvertContext<'_>) -> wing_photovault_migrate::MigrationResult<(u64, Vec<String>)> {
            Ok((1, vec!["custom convert ran".to_string()]))
        }
        fn verify(&self, _ctx: &VerifyContext<'_>) -> wing_photovault_migrate::MigrationResult<Vec<String>> {
            Ok(vec!["custom verify ran".to_string()])
        }
    }

    let clean_src = build_boundary_fixture(dir.path(), "v10_clean.db");
    let clean_dst = dir.path().join("v11_custom.db");
    let mut domains = default_domains();
    domains.push(Box::new(ExtraCheckDomain));
    let report = migrate_with_domains(
        &MigrationOptions::new(&clean_src, &clean_dst),
        &mut MigrationHooks::default(),
        &domains,
    )
    .unwrap();
    assert!(report.domains.iter().any(|d| d.id == "custom_check" && d.verified));
}

#[test]
fn dry_run_has_zero_side_effects_on_source_and_output() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10.db");
    let dst = dir.path().join("v11_dry.db");
    let fp_before = fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap();

    let mut opts = MigrationOptions::new(&src, &dst);
    opts.dry_run = true;
    let report = migrate_v10_to_v11(&opts, &mut MigrationHooks::default()).unwrap();
    assert!(report.dry_run);
    assert!(!report.output_published);
    assert!(!report.switch_eligible);
    assert!(!dst.exists());
    assert_eq!(
        fp_before,
        fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap()
    );
    // Ensure no leftover staging directories remain in `dir`.
    let entries: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["v10.db".to_string()]);
}

#[test]
fn rejects_empty_corrupt_missing_history_prototype_1003_v11_and_unknown_generations() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Empty 0-byte file
    let empty_0 = dir.path().join("empty0.db");
    fs::write(&empty_0, b"").unwrap();
    // 2. Empty SQLite DB (0 tables)
    let empty_sqlite = dir.path().join("empty_sqlite.db");
    Connection::open(&empty_sqlite).unwrap().execute_batch("PRAGMA user_version = 0;").unwrap();
    // 3. Corrupt garbage bytes
    let corrupt = dir.path().join("corrupt.db");
    fs::write(&corrupt, b"NOT-A-VALID-SQLITE-DATABASE-FILE").unwrap();
    // 4. Missing migration history (delete migration 10)
    let missing_hist = dir.path().join("missing_hist.db");
    {
        let c = create_empty_canonical_v10(&missing_hist).unwrap();
        c.execute("DELETE FROM schema_migrations WHERE version = 10", []).unwrap();
    }
    // 5. Prototype 1003
    let proto_1003 = dir.path().join("proto_1003.db");
    {
        let c = create_empty_canonical_v10(&proto_1003).unwrap();
        c.execute_batch("PRAGMA user_version = 1003;").unwrap();
    }
    // 6. Real v11 database
    let v11_src = dir.path().join("already_v11.db");
    drop(CatalogStore::create_new(&v11_src).unwrap());
    // 7. Unknown user_version = 99
    let unknown_99 = dir.path().join("unknown_99.db");
    {
        let c = create_empty_canonical_v10(&unknown_99).unwrap();
        c.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    // 8. Unexpected extra table
    let extra_tbl = dir.path().join("extra_tbl.db");
    {
        let c = create_empty_canonical_v10(&extra_tbl).unwrap();
        c.execute_batch("CREATE TABLE unexpected_ext (id INTEGER PRIMARY KEY);").unwrap();
    }

    for (idx, bad_src) in [
        empty_0,
        empty_sqlite,
        corrupt,
        missing_hist,
        proto_1003,
        v11_src,
        unknown_99,
        extra_tbl,
    ]
    .iter()
    .enumerate()
    {
        let dst = dir.path().join(format!("out_{idx}.db"));
        let fp_before = fingerprint_source(bad_src, MigrationStage::PreflightPaths).unwrap();
        let err = migrate_v10_to_v11(
            &MigrationOptions::new(bad_src, &dst),
            &mut MigrationHooks::default(),
        )
        .unwrap_err();
        assert!(!dst.exists(), "output must not exist for rejected source {}", bad_src.display());
        assert_eq!(
            fp_before,
            fingerprint_source(bad_src, MigrationStage::PreflightPaths).unwrap(),
            "rejected source {} must remain byte-for-byte unchanged",
            bad_src.display()
        );
        assert!(
            matches!(
                err.kind.as_ref(),
                MigrationErrorKind::UnsupportedSourceSchema(_) | MigrationErrorKind::Sqlite(_)
            ),
            "unexpected error for {}: {:?}",
            bad_src.display(),
            err.kind
        );
    }
}

#[test]
fn wal_uncheckpointed_dedicated_copy_captures_latest_commit_without_mutating_source() {
    let dir = tempfile::tempdir().unwrap();
    let live_src = build_boundary_fixture(dir.path(), "live_v10.db");

    // Put live_src in WAL mode with autocheckpoint disabled and commit Asset 200 ONLY in -wal.
    let writer = Connection::open(&live_src).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    // Hold a read transaction on a second connection so SQLite does not checkpoint on close.
    let reader = Connection::open(&live_src).unwrap();
    reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM assets;").unwrap();

    writer
        .execute(
            "INSERT INTO assets (id, rating, pick_status, is_favorite, hot_pinned, created_at, updated_at, public_id)
             VALUES (200, 4, 'picked', 1, 0, '2025-05-01T00:00:00+00:00', '2025-05-01T00:00:00+00:00', 'pub-wal-only-200')",
            [],
        )
        .unwrap();

    // Copy main DB + -wal into a dedicated copy directory while Asset 200 is only in -wal.
    let copy_dir = dir.path().join("dedicated_copy");
    fs::create_dir_all(&copy_dir).unwrap();
    let copy_db = copy_dir.join("cat.db");
    let copy_wal = copy_dir.join("cat.db-wal");
    fs::copy(&live_src, &copy_db).unwrap();
    fs::copy(dir.path().join("live_v10.db-wal"), &copy_wal).unwrap();

    // Close live connections.
    reader.execute_batch("COMMIT;").unwrap();
    drop(reader);
    drop(writer);

    // Sanity check: -wal is non-empty and main DB alone does NOT have Asset 200.
    assert!(fs::metadata(&copy_wal).unwrap().len() > 32);

    let fp_before = fingerprint_source(&copy_db, MigrationStage::PreflightPaths).unwrap();
    assert!(fp_before.wal.exists);
    assert!(!fp_before.shm.exists);

    let dst = dir.path().join("v11_from_wal.db");
    let report =
        migrate_v10_to_v11(&MigrationOptions::new(&copy_db, &dst), &mut MigrationHooks::default())
            .unwrap();
    assert!(report.output_published);
    assert!(report.wal_frames_applied > 0);

    // Input copy DB and -wal MUST remain byte-for-byte identical, and NO -shm created!
    let fp_after = fingerprint_source(&copy_db, MigrationStage::FinalizeAndPublish).unwrap();
    assert_eq!(fp_before, fp_after);
    assert!(!fp_after.shm.exists);

    // Verify Asset 200 from the WAL commit IS present in the migrated v11 output!
    let v11_conn = Connection::open(&dst).unwrap();
    let pub_id: String = v11_conn
        .query_row("SELECT public_id FROM assets WHERE id = 200", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pub_id, "pub-wal-only-200");
}

#[test]
fn rejects_inconsistent_truncated_wal_and_rollback_journal_and_orphaned_shm() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Truncated/corrupted -wal
    let s1 = build_boundary_fixture(dir.path(), "bad_wal.db");
    fs::write(dir.path().join("bad_wal.db-wal"), b"truncated-wal-bytes").unwrap();
    let fp1 = fingerprint_source(&s1, MigrationStage::PreflightPaths).unwrap();
    let err1 = migrate_v10_to_v11(
        &MigrationOptions::new(&s1, dir.path().join("out1.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err1.stage, MigrationStage::SnapshotSource);
    assert!(matches!(err1.kind.as_ref(), MigrationErrorKind::InconsistentSnapshot(_)));
    assert_eq!(fp1, fingerprint_source(&s1, MigrationStage::PreflightPaths).unwrap());

    // 2. Unrecovered -journal
    let s2 = build_boundary_fixture(dir.path(), "has_journal.db");
    fs::write(dir.path().join("has_journal.db-journal"), b"rollback-journal").unwrap();
    let err2 = migrate_v10_to_v11(
        &MigrationOptions::new(&s2, dir.path().join("out2.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err2.stage, MigrationStage::SnapshotSource);
    assert!(matches!(err2.kind.as_ref(), MigrationErrorKind::InconsistentSnapshot(_)));

    // 3. Orphaned -shm without -wal
    let s3 = build_boundary_fixture(dir.path(), "orphan_shm.db");
    fs::write(dir.path().join("orphan_shm.db-shm"), b"orphan-shm").unwrap();
    let err3 = migrate_v10_to_v11(
        &MigrationOptions::new(&s3, dir.path().join("out3.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err3.stage, MigrationStage::SnapshotSource);
    assert!(matches!(err3.kind.as_ref(), MigrationErrorKind::InconsistentSnapshot(_)));
}

#[test]
fn rejects_concurrent_writer_mutating_source_mid_migration() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "mutating_v10.db");
    let dst = dir.path().join("out.db");

    let src_clone = src.clone();
    let mut hooks = MigrationHooks {
        before_stage: Some(Box::new(move |stage| {
            if stage == MigrationStage::FinalizeAndPublish {
                let c = Connection::open(&src_clone).unwrap();
                c.execute("UPDATE assets SET rating = 2 WHERE id = 103", [])
                    .unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    };

    let err = migrate_v10_to_v11(&MigrationOptions::new(&src, &dst), &mut hooks).unwrap_err();
    assert_eq!(err.stage, MigrationStage::FinalizeAndPublish);
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::SourceMutated(_)));
    assert!(!dst.exists());
}

#[test]
fn rejects_unfinished_operations_in_operation_journal() {
    let dir = tempfile::tempdir().unwrap();
    for state in ["planned", "copied", "verified", "unknown_state"] {
        let src = build_boundary_fixture(dir.path(), &format!("open_{state}.db"));
        {
            let c = Connection::open(&src).unwrap();
            c.execute(
                "INSERT INTO operation_journal (id, op_group_id, op_type, state, created_at, updated_at)
                 VALUES (99, 'grp-open', 'move', ?1, '2025-03-01T00:00:00+00:00', '2025-03-01T00:00:00+00:00')",
                params![state],
            )
            .unwrap();
        }
        let dst = dir.path().join(format!("out_{state}.db"));
        let err = migrate_v10_to_v11(
            &MigrationOptions::new(&src, &dst),
            &mut MigrationHooks::default(),
        )
        .unwrap_err();
        assert_eq!(err.stage, MigrationStage::ValidateSource);
        assert!(matches!(
            err.kind.as_ref(),
            MigrationErrorKind::UnfinishedOperations {
                count: 1,
                first_id: 99,
                ..
            }
        ));
        assert!(!dst.exists());
    }
}

#[test]
fn protects_same_entity_aliases_existing_empty_file_existing_output_and_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10.db");
    let fp_before = fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap();

    // 1. Same path as input
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &src),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::OutputConflict(_)));

    // 2. Hardlink alias to input
    let alias = dir.path().join("alias_v10.db");
    fs::hard_link(&src, &alias).unwrap();
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &alias),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::OutputConflict(_)));
    fs::remove_file(&alias).unwrap();
    assert_eq!(fp_before, fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap());

    // 3. Existing 0-byte empty file
    let empty_out = dir.path().join("empty_out.db");
    fs::write(&empty_out, b"").unwrap();
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &empty_out),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::OutputConflict(_)));
    assert!(empty_out.exists());
    assert_eq!(fs::metadata(&empty_out).unwrap().len(), 0);

    // 4. Existing non-empty output file
    let existing_out = dir.path().join("existing_out.db");
    fs::write(&existing_out, b"KEEP-ME").unwrap();
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &existing_out),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::OutputConflict(_)));
    assert_eq!(fs::read(&existing_out).unwrap(), b"KEEP-ME");

    // 5. Existing output -wal sidecar
    let sidecar_out = dir.path().join("sidecar_out.db");
    let sidecar_wal = dir.path().join("sidecar_out.db-wal");
    fs::write(&sidecar_wal, b"KEEP-WAL").unwrap();
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &sidecar_out),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::OutputConflict(_)));
    assert!(!sidecar_out.exists());
    assert_eq!(fs::read(&sidecar_wal).unwrap(), b"KEEP-WAL");
}

#[test]
fn protects_competitor_file_appearing_right_before_publish() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10.db");
    let dst = dir.path().join("race_out.db");

    let dst_clone = dst.clone();
    let mut hooks = MigrationHooks {
        before_stage: Some(Box::new(move |stage| {
            if stage == MigrationStage::FinalizeAndPublish {
                fs::write(&dst_clone, b"COMPETITOR-DATA").unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    };

    let err = migrate_v10_to_v11(&MigrationOptions::new(&src, &dst), &mut hooks).unwrap_err();
    assert_eq!(err.stage, MigrationStage::FinalizeAndPublish);
    assert!(matches!(err.kind.as_ref(), MigrationErrorKind::OutputConflict(_)));
    // Competitor file MUST be preserved intact and NEVER deleted by cleanup!
    assert_eq!(fs::read(&dst).unwrap(), b"COMPETITOR-DATA");
}

#[test]
fn rejects_unconvertible_boundaries_with_table_column_rowid_and_reason() {
    let dir = tempfile::tempdir().unwrap();

    // 1. NULL public_id
    let s1 = build_boundary_fixture(dir.path(), "null_pub.db");
    Connection::open(&s1)
        .unwrap()
        .execute("UPDATE assets SET public_id = NULL WHERE id = 103", [])
        .unwrap();
    let e1 = migrate_v10_to_v11(
        &MigrationOptions::new(&s1, dir.path().join("o1.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    match e1.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "assets");
            assert_eq!(location.column, "public_id");
            assert_eq!(location.row_id, "103");
        }
        other => panic!("expected ConversionFailure, got {other:?}"),
    }

    // 2. Empty public_id
    let s2 = build_boundary_fixture(dir.path(), "empty_pub.db");
    Connection::open(&s2)
        .unwrap()
        .execute("UPDATE assets SET public_id = '' WHERE id = 103", [])
        .unwrap();
    let e2 = migrate_v10_to_v11(
        &MigrationOptions::new(&s2, dir.path().join("o2.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    match e2.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "assets");
            assert_eq!(location.column, "public_id");
            assert_eq!(location.row_id, "103");
        }
        other => panic!("expected ConversionFailure, got {other:?}"),
    }

    // 3. Non-canonical timestamp ('Z' suffix)
    let s3 = build_boundary_fixture(dir.path(), "bad_ts.db");
    Connection::open(&s3)
        .unwrap()
        .execute(
            "UPDATE files SET last_verified_at = '2025-06-15T12:34:56Z' WHERE id = 30",
            [],
        )
        .unwrap();
    let e3 = migrate_v10_to_v11(
        &MigrationOptions::new(&s3, dir.path().join("o3.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    match e3.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "files");
            assert_eq!(location.column, "last_verified_at");
            assert_eq!(location.row_id, "30");
        }
        other => panic!("expected ConversionFailure, got {other:?}"),
    }

    // 4. Multi-parent content_id (content 10 owned by both asset 100 and asset 101)
    let s4 = build_boundary_fixture(dir.path(), "multi_parent.db");
    Connection::open(&s4)
        .unwrap()
        .execute("UPDATE files SET asset_id = 101 WHERE id = 31", [])
        .unwrap();
    let e4 = migrate_v10_to_v11(
        &MigrationOptions::new(&s4, dir.path().join("o4.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    match e4.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "files");
            assert_eq!(location.column, "asset_id");
            assert_eq!(location.row_id, "31");
        }
        other => panic!("expected ConversionFailure, got {other:?}"),
    }

    // 5. Missing FK reference (dangling asset_id = 99999)
    let s5 = build_boundary_fixture(dir.path(), "dangling_fk.db");
    {
        let c = Connection::open(&s5).unwrap();
        c.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        c.execute("UPDATE files SET asset_id = 99999 WHERE id = 35", [])
            .unwrap();
    }
    let e5 = migrate_v10_to_v11(
        &MigrationOptions::new(&s5, dir.path().join("o5.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    match e5.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "files");
            assert_eq!(location.row_id, "35");
        }
        other => panic!("expected ConversionFailure, got {other:?}"),
    }

    // 6. Reserved catalog_meta key collision
    let s6 = build_boundary_fixture(dir.path(), "meta_collision.db");
    Connection::open(&s6)
        .unwrap()
        .execute(
            "INSERT INTO catalog_meta (key, value, updated_at) VALUES ('schema_version', '10', '2025-01-01 00:00:00')",
            [],
        )
        .unwrap();
    let e6 = migrate_v10_to_v11(
        &MigrationOptions::new(&s6, dir.path().join("o6.db")),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    match e6.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "catalog_meta");
            assert_eq!(location.column, "key");
            assert_eq!(location.row_id, "schema_version");
        }
        other => panic!("expected ConversionFailure, got {other:?}"),
    }
}

#[test]
fn handles_prestart_and_midwrite_disk_full_faults_and_interruption_then_retries_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10.db");
    let fp_before = fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap();

    // 1. Pre-start insufficient disk space
    let dst1 = dir.path().join("fail_prestart_space.db");
    let mut hooks1 = MigrationHooks {
        available_bytes_override: Some(512),
        ..Default::default()
    };
    let e1 = migrate_v10_to_v11(&MigrationOptions::new(&src, &dst1), &mut hooks1).unwrap_err();
    assert_eq!(e1.stage, MigrationStage::PreflightPaths);
    assert!(e1.is_disk_full());
    assert!(!dst1.exists());

    // 2. Mid-write SQLITE_FULL via max_page_count (add a large raw_json payload so ConvertDomains
    //    must allocate new SQLite pages and hits genuine SQLITE_FULL mid-write).
    let src_mid = build_boundary_fixture(dir.path(), "v10_midfull.db");
    {
        let c = Connection::open(&src_mid).unwrap();
        let big_pad = "x".repeat(32 * 1024);
        let big_json = format!(
            r#"{{"DateTimeOriginal":"2025:03:01 10:20:30","SubSecTimeOriginal":"45","OffsetTimeOriginal":"+09:00","pad":"{big_pad}"}}"#
        );
        c.execute(
            "UPDATE content_metadata SET raw_json = ?1 WHERE content_id = 10",
            params![big_json],
        )
        .unwrap();
    }
    let dst2 = dir.path().join("fail_midwrite_space.db");
    let mut hooks2 = MigrationHooks {
        target_max_page_count: Some(1),
        ..Default::default()
    };
    let e2 = migrate_v10_to_v11(&MigrationOptions::new(&src_mid, &dst2), &mut hooks2).unwrap_err();
    assert_eq!(e2.stage, MigrationStage::ConvertDomains);
    assert!(e2.is_disk_full(), "expected disk full error, got {:?}", e2.kind);
    assert!(!dst2.exists());
    assert!(!e2.progress_log.is_empty());

    // 3. Simulated read/write error during ConvertDomains
    let dst3 = dir.path().join("fail_convert_io.db");
    let mut hooks3 = MigrationHooks {
        before_stage: Some(Box::new(|stage| {
            if stage == MigrationStage::ConvertDomains {
                return Err("simulated I/O error during conversion".to_string());
            }
            Ok(())
        })),
        ..Default::default()
    };
    let e3 = migrate_v10_to_v11(&MigrationOptions::new(&src, &dst3), &mut hooks3).unwrap_err();
    assert_eq!(e3.stage, MigrationStage::ConvertDomains);
    assert!(!dst3.exists());

    // 4. Simulated interruption right before FinalizeAndPublish
    let dst4 = dir.path().join("fail_before_publish.db");
    let mut hooks4 = MigrationHooks {
        before_stage: Some(Box::new(|stage| {
            if stage == MigrationStage::FinalizeAndPublish {
                return Err("simulated interruption before publish".to_string());
            }
            Ok(())
        })),
        ..Default::default()
    };
    let e4 = migrate_v10_to_v11(&MigrationOptions::new(&src, &dst4), &mut hooks4).unwrap_err();
    assert_eq!(e4.stage, MigrationStage::FinalizeAndPublish);
    assert!(!dst4.exists());

    // Source is still completely untouched after all 4 failures.
    assert_eq!(fp_before, fingerprint_source(&src, MigrationStage::PreflightPaths).unwrap());

    // 5. Retry from original untouched source into a brand-new output path succeeds cleanly!
    let dst_retry = dir.path().join("retry_ok.db");
    let report = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &dst_retry),
        &mut MigrationHooks::default(),
    )
    .unwrap();
    assert!(report.output_published);
    assert!(!report.switch_eligible);
    CatalogStore::validate_candidate(&dst_retry).unwrap();
}

#[test]
fn cli_json_output_and_clean_stdout_stderr_separation() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "v10.db");
    let dst = dir.path().join("cli_out.db");

    let bin = env!("CARGO_BIN_EXE_wingpv-migrate");
    let ok_out = Command::new(bin)
        .args([
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&ok_out.stdout)
        .expect("stdout must be pure valid JSON with no progress noise");
    assert_eq!(parsed["output_published"], true);
    assert_eq!(parsed["switch_eligible"], false);
    assert!(!ok_out.stderr.is_empty(), "progress should be emitted to stderr");

    // Re-running against the now-existing output path fails cleanly with structured JSON error.
    let err_out = Command::new(bin)
        .args([
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!err_out.status.success());
    let err_json: serde_json::Value = serde_json::from_slice(&err_out.stdout)
        .expect("error stdout must be pure valid JSON");
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["failed_stage"], "preflight_paths");
    assert_eq!(err_json["output_published"], false);
    assert_eq!(err_json["switch_eligible"], false);
}

#[test]
fn review_p1_rejects_hardlink_and_symlink_input_aliases_to_prevent_wal_bypass() {
    let dir = tempfile::tempdir().unwrap();
    let real_db = build_boundary_fixture(dir.path(), "real_v10.db");

    // 1. Multi-hardlink alias pointing to real_db: rejected so sidecar location is never ambiguous.
    let hardlink_alias = dir.path().join("alias_hardlink.db");
    fs::hard_link(&real_db, &hardlink_alias).unwrap();

    let dst1 = dir.path().join("out_from_hardlink.db");
    let err1 = migrate_v10_to_v11(
        &MigrationOptions::new(&hardlink_alias, &dst1),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err1.stage, MigrationStage::PreflightPaths);
    assert!(matches!(
        err1.kind.as_ref(),
        MigrationErrorKind::InconsistentSnapshot(_)
    ));
    assert!(!dst1.exists());

    // Even passing real_db while nlink > 1 is rejected fail-closed.
    let dst2 = dir.path().join("out_from_real_nlink2.db");
    let err2 = migrate_v10_to_v11(
        &MigrationOptions::new(&real_db, &dst2),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err2.stage, MigrationStage::PreflightPaths);
    assert!(matches!(
        err2.kind.as_ref(),
        MigrationErrorKind::InconsistentSnapshot(_)
    ));
    assert!(!dst2.exists());

    fs::remove_file(&hardlink_alias).unwrap();

    // 2. Symlink alias pointing to real_db (when OS permits creating symlinks): rejected fail-closed.
    let symlink_alias = dir.path().join("alias_symlink.db");
    #[cfg(unix)]
    let symlink_res = std::os::unix::fs::symlink(&real_db, &symlink_alias);
    #[cfg(windows)]
    let symlink_res = std::os::windows::fs::symlink_file(&real_db, &symlink_alias);
    if symlink_res.is_ok() {
        let dst3 = dir.path().join("out_from_symlink.db");
        let err3 = migrate_v10_to_v11(
            &MigrationOptions::new(&symlink_alias, &dst3),
            &mut MigrationHooks::default(),
        )
        .unwrap_err();
        assert_eq!(err3.stage, MigrationStage::PreflightPaths);
        assert!(matches!(
            err3.kind.as_ref(),
            MigrationErrorKind::InconsistentSnapshot(_)
        ));
        assert!(!dst3.exists());
    }
}

#[test]
fn review_p2_rejects_non_integer_sqlite_sequence_instead_of_truncating() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Non-integer TEXT '500' in sqlite_sequence for assets must fail closed, never truncate to max(id)=103.
    let src1 = build_boundary_fixture(dir.path(), "text_seq_assets.db");
    Connection::open(&src1)
        .unwrap()
        .execute("UPDATE sqlite_sequence SET seq = '500' WHERE name = 'assets'", [])
        .unwrap();
    let dst1 = dir.path().join("out_text_seq_assets.db");
    let err1 = migrate_v10_to_v11(
        &MigrationOptions::new(&src1, &dst1),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err1.stage, MigrationStage::ConvertDomains);
    match err1.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "sqlite_sequence");
            assert_eq!(location.column, "seq");
            assert_eq!(location.row_id, "assets");
        }
        other => panic!("expected ConversionFailure for TEXT sqlite_sequence, got {other:?}"),
    }
    assert!(!dst1.exists());

    // 2. Non-integer TEXT '1' in sqlite_sequence for trash_records must fail closed in D9 gate.
    let src2 = build_boundary_fixture(dir.path(), "text_seq_trash.db");
    Connection::open(&src2)
        .unwrap()
        .execute(
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('trash_records', '1')",
            [],
        )
        .unwrap();
    let dst2 = dir.path().join("out_text_seq_trash.db");
    let err2 = migrate_v10_to_v11(
        &MigrationOptions::new(&src2, &dst2),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err2.stage, MigrationStage::ConvertDomains);
    match err2.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "sqlite_sequence");
            assert_eq!(location.column, "seq");
            assert_eq!(location.row_id, "trash_records");
        }
        other => panic!("expected ConversionFailure for TEXT trash_records seq, got {other:?}"),
    }
    assert!(!dst2.exists());
}

#[test]
fn review_p2_rejects_non_unique_replacement_of_unique_v10_index() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "non_unique_pub_idx.db");
    {
        let c = Connection::open(&src).unwrap();
        c.execute_batch(
            "DROP INDEX idx_assets_public_id;
             CREATE INDEX idx_assets_public_id ON assets(public_id);",
        )
        .unwrap();
    }

    let dst = dir.path().join("out_non_unique.db");
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &dst),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err.stage, MigrationStage::ValidateSource);
    assert!(matches!(
        err.kind.as_ref(),
        MigrationErrorKind::UnsupportedSourceSchema(msg) if msg.contains("idx_assets_public_id")
    ));
    assert!(!dst.exists());
}

#[cfg(windows)]
fn windows_short_path(path: &Path) -> std::path::PathBuf {
    // Keep Rust unsafe-free. Pass the path as data and explicitly encode the result.
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .env("WINGPV_TEST_LONG_PATH", path)
        .arg(r#"
            $ErrorActionPreference = 'Stop'
            Add-Type -Namespace Test -Name Paths -MemberDefinition '
                [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
                public static extern uint GetShortPathNameW(string path, System.Text.StringBuilder buffer, uint size);'
            $buf = New-Object System.Text.StringBuilder 32768
            $n = [Test.Paths]::GetShortPathNameW($env:WINGPV_TEST_LONG_PATH, $buf, $buf.Capacity)
            if (!$n -or $n -ge $buf.Capacity) {
                throw "GetShortPathNameW failed (length $n, error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()))"
            }
            [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
            [Console]::Write($buf.ToString())
        "#)
        .output()
        .expect("launch Windows PowerShell for GetShortPathNameW");
    assert!(
        out.status.success(),
        "short path query failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let short = String::from_utf8(out.stdout).unwrap();
    assert!(!short.is_empty(), "empty GetShortPathNameW result");
    short.into()
}

#[test]
fn review2_p1_rejects_windows_83_short_name_and_non_canonical_filename_alias() {
    let dir = tempfile::tempdir().unwrap();
    let long_db = build_boundary_fixture(dir.path(), "LongCatalogName.db");

    // Put an uncheckpointed WAL commit onto LongCatalogName.db so bypassing the WAL would lose data.
    {
        let writer = Connection::open(&long_db).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        let reader = Connection::open(&long_db).unwrap();
        reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM assets;").unwrap();
        writer
            .execute(
                "INSERT INTO assets (id, rating, pick_status, is_favorite, hot_pinned, created_at, updated_at, public_id)
                 VALUES (300, 5, 'picked', 1, 0, '2025-05-01T00:00:00+00:00', '2025-05-01T00:00:00+00:00', 'pub-wal-300')",
                [],
            )
            .unwrap();

        let copy_dir = dir.path().join("copy_83");
        fs::create_dir_all(&copy_dir).unwrap();
        let copy_long = copy_dir.join("LongCatalogName.db");
        let copy_wal = copy_dir.join("LongCatalogName.db-wal");
        fs::copy(&long_db, &copy_long).unwrap();
        fs::copy(dir.path().join("LongCatalogName.db-wal"), &copy_wal).unwrap();

        reader.execute_batch("COMMIT;").unwrap();
        drop(reader);
        drop(writer);

        #[cfg(windows)]
        {
            let short_path = windows_short_path(&copy_long);
            assert!(same_file::is_same_file(&short_path, &copy_long).unwrap());
            if short_path.file_name() == copy_long.file_name() {
                eprintln!("Skipping only the 8.3 check: GetShortPathNameW returned the long filename (no short alias)");
            } else {
                eprintln!("Checking 8.3 alias: {}", short_path.display());
                let dst_83 = dir.path().join("out_from_83.db");
                let err = migrate_v10_to_v11(
                    &MigrationOptions::new(&short_path, &dst_83),
                    &mut MigrationHooks::default(),
                )
                .unwrap_err();
                assert_eq!(err.stage, MigrationStage::PreflightPaths);
                assert!(matches!(
                    err.kind.as_ref(),
                    MigrationErrorKind::InconsistentSnapshot(_)
                ));
                assert!(!dst_83.exists());
            }

            // 2. Different-case filename alias on Windows is also rejected as non-canonical.
            let upper_alias = copy_dir.join("LONGCATALOGNAME.DB");
            let dst_case = dir.path().join("out_from_case_alias.db");
            let err_case = migrate_v10_to_v11(
                &MigrationOptions::new(&upper_alias, &dst_case),
                &mut MigrationHooks::default(),
            )
            .unwrap_err();
            assert_eq!(err_case.stage, MigrationStage::PreflightPaths);
            assert!(matches!(
                err_case.kind.as_ref(),
                MigrationErrorKind::InconsistentSnapshot(_)
            ));
            assert!(!dst_case.exists());
        }

        // 3. Passing the exact canonical long name succeeds and captures Asset 300 from WAL.
        let dst_ok = dir.path().join("out_from_long.db");
        let report = migrate_v10_to_v11(
            &MigrationOptions::new(&copy_long, &dst_ok),
            &mut MigrationHooks::default(),
        )
        .unwrap();
        assert!(report.output_published);
        assert!(report.wal_frames_applied > 0);
        let pub_id: String = Connection::open(&dst_ok)
            .unwrap()
            .query_row("SELECT public_id FROM assets WHERE id = 300", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pub_id, "pub-wal-300");
    }
}

#[test]
fn review2_p2_rejects_missing_table_unique_autoindex_on_contents() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "no_unique_contents.db");
    {
        let c = Connection::open(&src).unwrap();
        c.execute_batch(
            "PRAGMA foreign_keys = OFF;
             CREATE TABLE contents_no_unique (
                 id              INTEGER PRIMARY KEY AUTOINCREMENT,
                 hash_algo       TEXT NOT NULL,
                 hash_hex        TEXT NOT NULL,
                 byte_size       INTEGER NOT NULL,
                 partial_hash    TEXT,
                 media_kind      TEXT NOT NULL,
                 format          TEXT NOT NULL,
                 created_at      TEXT NOT NULL
             );
             INSERT INTO contents_no_unique SELECT * FROM contents;
             DROP TABLE contents;
             ALTER TABLE contents_no_unique RENAME TO contents;
             CREATE INDEX idx_contents_size ON contents(byte_size);
             CREATE INDEX idx_contents_format ON contents(format);",
        )
        .unwrap();
    }

    let dst = dir.path().join("out_no_unique_contents.db");
    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &dst),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err.stage, MigrationStage::ValidateSource);
    assert!(matches!(
        err.kind.as_ref(),
        MigrationErrorKind::UnsupportedSourceSchema(msg) if msg.contains("contents")
    ));
    assert!(!dst.exists());
}

#[test]
fn review2_p2_rejects_duplicate_sqlite_sequence_rows_for_assets_and_trash() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Duplicate sqlite_sequence rows for assets (10 followed by 500) must be rejected.
    let src1 = build_boundary_fixture(dir.path(), "dup_seq_assets.db");
    {
        let c = Connection::open(&src1).unwrap();
        c.execute("DELETE FROM sqlite_sequence WHERE name = 'assets'", [])
            .unwrap();
        c.execute(
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('assets', 10), ('assets', 500)",
            [],
        )
        .unwrap();
    }
    let dst1 = dir.path().join("out_dup_seq_assets.db");
    let err1 = migrate_v10_to_v11(
        &MigrationOptions::new(&src1, &dst1),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err1.stage, MigrationStage::ConvertDomains);
    match err1.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "sqlite_sequence");
            assert_eq!(location.column, "name");
            assert_eq!(location.row_id, "assets");
        }
        other => panic!("expected ConversionFailure for duplicate assets sequence, got {other:?}"),
    }
    assert!(!dst1.exists());

    // 2. Duplicate sqlite_sequence rows for trash_records (0 followed by 5) must be rejected in D9 gate.
    let src2 = build_boundary_fixture(dir.path(), "dup_seq_trash.db");
    Connection::open(&src2)
        .unwrap()
        .execute(
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('trash_records', 0), ('trash_records', 5)",
            [],
        )
        .unwrap();
    let dst2 = dir.path().join("out_dup_seq_trash.db");
    let err2 = migrate_v10_to_v11(
        &MigrationOptions::new(&src2, &dst2),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err2.stage, MigrationStage::ConvertDomains);
    match err2.kind.as_ref() {
        MigrationErrorKind::ConversionFailure { location, .. } => {
            assert_eq!(location.table, "sqlite_sequence");
            assert_eq!(location.column, "name");
            assert_eq!(location.row_id, "trash_records");
        }
        other => panic!("expected ConversionFailure for duplicate trash_records sequence, got {other:?}"),
    }
    assert!(!dst2.exists());
}

#[test]
fn rejects_v10_foreign_key_drift_without_data_violations() {
    use wing_photovault_migrate::v10::{CANONICAL_V10_MIGRATIONS, CANONICAL_V10_SCHEMA_SQL};

    for reference in [
        "",
        "REFERENCES assets(id)",
        "REFERENCES storages(id) ON DELETE CASCADE",
        "REFERENCES storages(id) ON UPDATE CASCADE",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.db");
        let dst = dir.path().join("out.db");
        let conn = Connection::open(&src).unwrap();
        let ddl = CANONICAL_V10_SCHEMA_SQL.replace(
            "src_storage_id  TEXT REFERENCES storages(id)",
            &format!("src_storage_id  TEXT {reference}"),
        );
        conn.execute_batch(&ddl).unwrap();
        for (version, name) in CANONICAL_V10_MIGRATIONS {
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, CURRENT_TIMESTAMP)",
                params![version, name],
            ).unwrap();
        }
        assert!(!conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap());
        drop(conn);

        let err = migrate_v10_to_v11(
            &MigrationOptions::new(&src, &dst),
            &mut MigrationHooks::default(),
        )
        .unwrap_err();
        assert_eq!(err.stage, MigrationStage::ValidateSource);
        assert!(
            matches!(err.kind.as_ref(), MigrationErrorKind::UnsupportedSourceSchema(reason)
            if reason.contains("operation_journal") && reason.contains("foreign keys")),
            "{reference}: {err}"
        );
        assert!(!dst.exists());
    }
}

#[test]
fn rejects_broken_reference_with_canonical_v10_foreign_keys() {
    let dir = tempfile::tempdir().unwrap();
    let src = build_boundary_fixture(dir.path(), "source.db");
    let dst = dir.path().join("out.db");
    let conn = Connection::open(&src).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
        UPDATE operation_journal SET src_storage_id = 'unknown-storage';",
    )
    .unwrap();
    assert!(conn.changes() > 0);
    drop(conn);

    let err = migrate_v10_to_v11(
        &MigrationOptions::new(&src, &dst),
        &mut MigrationHooks::default(),
    )
    .unwrap_err();
    assert_eq!(err.stage, MigrationStage::ValidateSource);
    assert!(
        matches!(err.kind.as_ref(), MigrationErrorKind::ConversionFailure { reason, .. }
        if reason.contains("broken foreign key reference to parent table 'storages'")),
        "{err}"
    );
    assert!(!dst.exists());
}
