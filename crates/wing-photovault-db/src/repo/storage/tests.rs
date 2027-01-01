use super::*;
use std::fs;
use std::path::PathBuf;
use rusqlite::params;
use tempfile::tempdir;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};
use wing_photovault_core::volume::VOLUME_ID_FILENAME;
use crate::error::DbError;
use crate::Database;

fn mk_storage(
    id: &str,
    root: PathBuf,
    tier: StorageTier,
    access_mode: AccessMode,
    backup_mode: BackupMode,
    volume_id: Option<&str>,
) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root,
        media: MediaType::Nvme,
        tier,
        access_mode,
        backup_mode,
        failure_domain: Some(format!("dom-{id}")),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: volume_id.map(str::to_string),
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

#[test]
fn storage_key_resolution_two_hosts_isolation_and_legacy_location_no_fallback() {
    let dir = tempdir().unwrap();
    let host_a_root = dir.path().join("host_a_hot");
    let host_b_root = dir.path().join("host_b_hot");
    fs::create_dir_all(&host_a_root).unwrap();
    // host_b_root intentionally NOT created yet (offline).

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-win", "Windows PC", "windows").unwrap();
    db.upsert_host("nas-eagle", "Eagle NAS", "freebsd").unwrap();

    let cfg = mk_storage(
        "ssd_hot_g",
        host_a_root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        None,
    );
    let key = db.upsert_storage_config(&cfg, false).unwrap();
    assert_eq!(db.resolve_storage_key("ssd_hot_g").unwrap(), Some(key));
    assert_eq!(
        db.resolve_storage_id(key).unwrap().as_deref(),
        Some("ssd_hot_g")
    );

    // Seed legacy_location with old 'online' history — must NEVER be used as fallback.
    db.conn()
        .execute(
            "INSERT INTO legacy_location(storage_key, root_path, status, last_seen_at)
                 VALUES (?1, '/legacy/path', 'online', 1000)",
            params![key],
        )
        .unwrap();
    let leg = db.get_legacy_location(key).unwrap().unwrap();
    assert_eq!(leg.status, "online");
    assert_eq!(leg.root_path, "/legacy/path");

    // Mount on host A and probe live -> Unregistered (online, volume_id=NULL).
    db.upsert_storage_mount("ssd_hot_g", "pc-win", &host_a_root)
        .unwrap();
    let a_before = db
        .inspect_mount_assessment("ssd_hot_g", "pc-win", None)
        .unwrap();
    assert_eq!(a_before.match_state, IdentityMatchState::Unobserved);

    let a_live = db.probe_mount_live("ssd_hot_g", "pc-win", false).unwrap();
    assert_eq!(
        a_live.match_state,
        IdentityMatchState::Unregistered { detected_id: None }
    );

    // Host B has NO mount yet -> Unmounted (must NOT fall back to host A or legacy_location).
    assert!(db.get_storage_mount("ssd_hot_g", "nas-eagle").unwrap().is_none());
    let b_unmounted = db
        .inspect_mount_assessment("ssd_hot_g", "nas-eagle", None)
        .unwrap();
    assert_eq!(b_unmounted.match_state, IdentityMatchState::Unmounted);

    // Register mount on host B -> starts Unobserved (does NOT inherit host A's probe).
    db.upsert_storage_mount("ssd_hot_g", "nas-eagle", &host_b_root)
        .unwrap();
    let b_unobserved = db
        .inspect_mount_assessment("ssd_hot_g", "nas-eagle", None)
        .unwrap();
    assert_eq!(b_unobserved.match_state, IdentityMatchState::Unobserved);

    // Seed a cataloged file on storage_key with presence='present', then probe host B offline.
    // Offline MUST NOT mark files as 'missing'.
    db.conn()
        .execute(
            "INSERT INTO files(storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, role, presence, created_at, updated_at)
                 VALUES(?1, '2026/a.jpg', 'a.jpg', 'a', '.jpg', 100, 1000, 'original', 'present', 1000, 1000)",
            params![key],
        )
        .unwrap();
    let b_offline = db
        .probe_mount_live("ssd_hot_g", "nas-eagle", false)
        .unwrap();
    assert_eq!(b_offline.match_state, IdentityMatchState::Offline);

    let presence: String = db
        .conn()
        .query_row(
            "SELECT presence FROM files WHERE storage_key = ?1 AND rel_path = '2026/a.jpg'",
            params![key],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(presence, "present", "offline probe must never mark files missing");
}

#[test]
fn staged_migration_of_eight_unregistered_storages_registration_and_reregistration() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Main PC", "windows").unwrap();
    db.upsert_host("h2", "Backup PC", "windows").unwrap();

    // 1. Set up 8 unregistered storages (matching B8 baseline of 8 storages with volume_id=NULL).
    let mut roots = Vec::new();
    for i in 1..=8 {
        let id = format!("storage_{i:02}");
        let root = dir.path().join(&id);
        fs::create_dir_all(&root).unwrap();
        let cfg = mk_storage(
            &id,
            root.clone(),
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            None,
        );
        db.upsert_storage_config(&cfg, false).unwrap();
        db.upsert_storage_mount(&id, "h1", &root).unwrap();
        db.upsert_storage_mount(&id, "h2", &root).unwrap();
        roots.push((id, root));
    }
    assert_eq!(db.list_storage_configs().unwrap().len(), 8);

    // 2. Before registration: AllowUnregistered passes, RequireVerified refuses.
    for (id, _) in &roots {
        let a = db
            .verify_live_for_operation(
                id,
                "h1",
                StoragePolicy::ManagedWrite,
                IdentityRequirement::AllowUnregistered,
                false,
                false,
            )
            .unwrap();
        assert_eq!(
            a.match_state,
            IdentityMatchState::Unregistered { detected_id: None }
        );
        assert!(db
            .verify_live_for_operation(
                id,
                "h1",
                StoragePolicy::ManagedWrite,
                IdentityRequirement::RequireVerified,
                false,
                false,
            )
            .is_err());
    }

    // 3. Register markers and volume_ids on all 8 storages (first via mount marker helper,
    //    rest via explicit register_storage_volume_id).
    for (idx, (id, root)) in roots.iter().enumerate() {
        let vid = format!("VOL-2026-{:02}", idx + 1);
        fs::write(root.join(VOLUME_ID_FILENAME), format!("{vid}\n")).unwrap();
        // Probe h2 beforehand to verify invalidate_identity clears ALL hosts.
        db.probe_mount_live(id, "h2", false).unwrap();

        if idx == 0 {
            let reg = db.register_volume_id_from_mount_marker(id, "h1").unwrap();
            assert_eq!(reg, vid);
        } else {
            db.register_storage_volume_id(id, &vid).unwrap();
        }

        // Registration must invalidate mount_probe across ALL hosts.
        assert_eq!(
            db.inspect_mount_assessment(id, "h1", None)
                .unwrap()
                .match_state,
            IdentityMatchState::Unobserved
        );
        assert_eq!(
            db.inspect_mount_assessment(id, "h2", None)
                .unwrap()
                .match_state,
            IdentityMatchState::Unobserved
        );

        // Re-probing now yields Verified and passes RequireVerified.
        let verified = db
            .verify_live_for_operation(
                id,
                "h1",
                StoragePolicy::ManagedWrite,
                IdentityRequirement::RequireVerified,
                false,
                false,
            )
            .unwrap();
        assert_eq!(
            verified.match_state,
            IdentityMatchState::Verified { volume_id: vid }
        );
    }

    // 4. Re-registration rules on storage_01:
    //    - Routine upsert_storage_config cannot silently change volume_id.
    let (s1_id, s1_root) = &roots[0];
    let conflicting_cfg = mk_storage(
        s1_id,
        s1_root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("VOL-OTHER"),
    );
    assert!(db.upsert_storage_config(&conflicting_cfg, false).is_err());

    //    - register_storage_volume_id refuses a different value.
    assert!(db.register_storage_volume_id(s1_id, "VOL-NEW-01").is_err());
    //    - reregister with wrong expected_previous refuses.
    assert!(db
        .reregister_storage_volume_id(s1_id, "WRONG-PREV", "VOL-NEW-01")
        .is_err());
    //    - reregister with exact previous succeeds and invalidates probes on all hosts.
    db.probe_mount_live(s1_id, "h2", false).unwrap();
    db.reregister_storage_volume_id(s1_id, "VOL-2026-01", "VOL-NEW-01")
        .unwrap();
    assert_eq!(
        db.inspect_mount_assessment(s1_id, "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );
    assert_eq!(
        db.inspect_mount_assessment(s1_id, "h2", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );

    // Old disk marker now fails with Mismatch until marker is updated.
    let mismatch = db.probe_mount_live(s1_id, "h1", false).unwrap();
    assert_eq!(
        mismatch.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "VOL-NEW-01".into(),
            detected_id: "VOL-2026-01".into(),
        }
    );
    assert!(db
        .verify_live_for_operation(
            s1_id,
            "h1",
            StoragePolicy::ManagedWrite,
            IdentityRequirement::AllowUnregistered,
            false,
            false,
        )
        .is_err());

    // Update disk marker -> Verified again.
    fs::write(s1_root.join(VOLUME_ID_FILENAME), "VOL-NEW-01\n").unwrap();
    let ok = db
        .verify_live_for_operation(
            s1_id,
            "h1",
            StoragePolicy::ManagedWrite,
            IdentityRequirement::RequireVerified,
            false,
            false,
        )
        .unwrap();
    assert_eq!(
        ok.match_state,
        IdentityMatchState::Verified {
            volume_id: "VOL-NEW-01".into()
        }
    );
}

#[test]
fn trigger_invalidation_stale_probe_id_and_concurrent_race_discard() {
    let dir = tempdir().unwrap();
    let root_a1 = dir.path().join("a1");
    let root_a2 = dir.path().join("a2");
    let root_b = dir.path().join("b");
    fs::create_dir_all(&root_a1).unwrap();
    fs::create_dir_all(&root_a2).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    for r in [&root_a1, &root_a2, &root_b] {
        fs::write(r.join(VOLUME_ID_FILENAME), "VOL-X\n").unwrap();
    }

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host 1", "windows").unwrap();
    db.upsert_host("h2", "Host 2", "linux").unwrap();
    let cfg = mk_storage(
        "hot_x",
        root_a1.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("VOL-X"),
    );
    db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("hot_x", "h1", &root_a1).unwrap();
    db.upsert_storage_mount("hot_x", "h2", &root_b).unwrap();

    let p1 = db.probe_mount_live("hot_x", "h1", false).unwrap();
    let p2 = db.probe_mount_live("hot_x", "h2", false).unwrap();
    assert!(matches!(p1.match_state, IdentityMatchState::Verified { .. }));
    assert!(matches!(p2.match_state, IdentityMatchState::Verified { .. }));

    // 1. Stale probe_id is rejected even when DB has a valid probe.
    let stale_view = db
        .inspect_mount_assessment("hot_x", "h1", Some("stale-probe-id"))
        .unwrap();
    assert_eq!(stale_view.match_state, IdentityMatchState::Unobserved);
    assert!(authorize_storage_operation(
        &p1,
        "stale-probe-id",
        StoragePolicy::ManagedWrite,
        IdentityRequirement::RequireVerified,
        false,
    )
    .is_err());

    // 2. Changing mount root_path on h1 invalidates h1 ONLY (h2 remains Verified).
    db.upsert_storage_mount("hot_x", "h1", &root_a2).unwrap();
    assert_eq!(
        db.inspect_mount_assessment("hot_x", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );
    assert!(matches!(
        db.inspect_mount_assessment("hot_x", "h2", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Verified { .. }
    ));

    // 3. Concurrent change during probe discards stale observation without writing mount_probe.
    let ctx = db.begin_mount_probe("hot_x", "h1").unwrap();
    let obs = execute_fs_probe(&ctx).unwrap();
    // Simulate concurrent mount path change before record_mount_probe commits.
    db.upsert_storage_mount("hot_x", "h1", &root_a1).unwrap();
    let outcome = db.record_mount_probe(&ctx, &obs).unwrap();
    assert_eq!(outcome, ProbeRecordOutcome::DiscardedStale);
    assert_eq!(
        db.inspect_mount_assessment("hot_x", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );

    // 4. Retiring storage invalidates ALL hosts via `invalidate_identity` trigger.
    db.probe_mount_live("hot_x", "h1", false).unwrap();
    db.set_storage_retired("hot_x", true).unwrap();
    assert_eq!(
        db.inspect_mount_assessment("hot_x", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );
    assert_eq!(
        db.inspect_mount_assessment("hot_x", "h2", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );
}

#[test]
fn misconnection_missing_marker_mismatch_and_offline_refused_fail_closed() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("drive");
    fs::create_dir_all(&root).unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();
    let cfg = mk_storage(
        "hot_1",
        root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("EXPECTED-VID"),
    );
    db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("hot_1", "h1", &root).unwrap();

    // 1. Missing marker -> MissingMarker, refused under both identity policies.
    let a_missing = db.probe_mount_live("hot_1", "h1", false).unwrap();
    assert_eq!(
        a_missing.match_state,
        IdentityMatchState::MissingMarker {
            expected_id: "EXPECTED-VID".into()
        }
    );
    for req in [
        IdentityRequirement::AllowUnregistered,
        IdentityRequirement::RequireVerified,
    ] {
        assert!(db
            .verify_live_for_operation(
                "hot_1",
                "h1",
                StoragePolicy::ManagedWrite,
                req,
                false,
                false,
            )
            .is_err());
    }

    // 2. Wrong marker -> Mismatch, refused under both policies (including ReadSource).
    fs::write(root.join(VOLUME_ID_FILENAME), "WRONG-VID\n").unwrap();
    let a_mismatch = db.probe_mount_live("hot_1", "h1", false).unwrap();
    assert_eq!(
        a_mismatch.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "EXPECTED-VID".into(),
            detected_id: "WRONG-VID".into(),
        }
    );
    assert!(db
        .verify_live_for_operation(
            "hot_1",
            "h1",
            StoragePolicy::ReadSource,
            IdentityRequirement::AllowUnregistered,
            false,
            false,
        )
        .is_err());

    // 3. Offline directory -> Offline, refused.
    fs::remove_dir_all(&root).unwrap();
    let a_off = db.probe_mount_live("hot_1", "h1", false).unwrap();
    assert_eq!(a_off.match_state, IdentityMatchState::Offline);
    assert!(db
        .verify_live_for_operation(
            "hot_1",
            "h1",
            StoragePolicy::ReadSource,
            IdentityRequirement::AllowUnregistered,
            false,
            false,
        )
        .is_err());
}

#[test]
fn operation_scoped_policy_matrix_protects_read_only_external_retired_sealed_and_backup() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();

    let specs = [
        (
            "hot_managed",
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            false,
        ),
        (
            "archive_managed",
            StorageTier::Archive,
            AccessMode::Managed,
            BackupMode::None,
            false,
        ),
        (
            "quarantine_managed",
            StorageTier::Quarantine,
            AccessMode::Managed,
            BackupMode::None,
            false,
        ),
        (
            "hot_readonly",
            StorageTier::Hot,
            AccessMode::ReadOnly,
            BackupMode::None,
            false,
        ),
        (
            "backup_external",
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::External,
            false,
        ),
        (
            "backup_managed",
            StorageTier::Backup,
            AccessMode::Managed,
            BackupMode::Managed,
            false,
        ),
        (
            "hot_retired",
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            true,
        ),
    ];

    for (id, tier, access, backup, retired) in specs {
        let root = dir.path().join(id);
        fs::create_dir_all(&root).unwrap();
        let vid = format!("VID-{id}");
        fs::write(root.join(VOLUME_ID_FILENAME), format!("{vid}\n")).unwrap();
        let cfg = mk_storage(id, root.clone(), tier, access, backup, Some(&vid));
        db.upsert_storage_config(&cfg, retired).unwrap();
        db.upsert_storage_mount(id, "h1", &root).unwrap();
    }

    let check = |id: &str, policy: StoragePolicy, sealed: bool| {
        db.verify_live_for_operation(
            id,
            "h1",
            policy,
            IdentityRequirement::RequireVerified,
            sealed,
            false,
        )
        .is_ok()
    };

    // ReadSource is allowed on all verified online storages (including read_only/external/retired/sealed).
    for (id, _, _, _, _) in specs {
        assert!(check(id, StoragePolicy::ReadSource, true), "ReadSource failed for {id}");
    }

    // read_only, external, and retired MUST reject EVERY mutating policy.
    let mutating = [
        StoragePolicy::ManagedWrite,
        StoragePolicy::MutableStorage,
        StoragePolicy::TierMove,
        StoragePolicy::ArchiveEvict,
        StoragePolicy::ConflictTarget,
        StoragePolicy::BackupWrite,
    ];
    for protected_id in ["hot_readonly", "backup_external", "hot_retired"] {
        for policy in mutating {
            assert!(
                !check(protected_id, policy, false),
                "{protected_id} unexpectedly permitted {policy:?}"
            );
        }
    }

    // hot_managed: ManagedWrite/MutableStorage/TierMove/ConflictTarget OK; ArchiveEvict/BackupWrite refused.
    assert!(check("hot_managed", StoragePolicy::ManagedWrite, false));
    assert!(check("hot_managed", StoragePolicy::MutableStorage, false));
    assert!(check("hot_managed", StoragePolicy::TierMove, false));
    assert!(check("hot_managed", StoragePolicy::ConflictTarget, false));
    assert!(!check("hot_managed", StoragePolicy::ArchiveEvict, false));
    assert!(!check("hot_managed", StoragePolicy::BackupWrite, false));

    // archive_managed: ArchiveEvict OK.
    assert!(check("archive_managed", StoragePolicy::ArchiveEvict, false));

    // quarantine_managed: MutableStorage OK; TierMove refused.
    assert!(check("quarantine_managed", StoragePolicy::MutableStorage, false));
    assert!(!check("quarantine_managed", StoragePolicy::TierMove, false));

    // backup_managed: BackupWrite OK when not sealed, refused when sealed; ManagedWrite/ConflictTarget refused.
    assert!(check("backup_managed", StoragePolicy::BackupWrite, false));
    assert!(!check("backup_managed", StoragePolicy::BackupWrite, true));
    assert!(!check("backup_managed", StoragePolicy::ManagedWrite, false));
    assert!(!check("backup_managed", StoragePolicy::ConflictTarget, false));
}

#[test]
fn dry_run_probe_and_verify_perform_zero_db_writes() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("dryrun-catalog.db");
    let root = dir.path().join("hot");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(VOLUME_ID_FILENAME), "VID-DRY\n").unwrap();

    {
        let db = Database::create_new(&db_path).unwrap();
        db.upsert_host("h1", "PC", "windows").unwrap();
        let cfg = mk_storage(
            "hot_dry",
            root.clone(),
            StorageTier::Hot,
            AccessMode::Managed,
            BackupMode::None,
            Some("VID-DRY"),
        );
        db.upsert_storage_config(&cfg, false).unwrap();
        db.upsert_storage_mount("hot_dry", "h1", &root).unwrap();
        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    // Open strictly read-only (PRAGMA query_only = ON) — any write attempt would fail!
    let ro = Database::open_read_only(&db_path).unwrap();
    let assessment = ro
        .verify_live_for_operation(
            "hot_dry",
            "h1",
            StoragePolicy::ManagedWrite,
            IdentityRequirement::RequireVerified,
            false,
            true,
        )
        .unwrap();
    assert_eq!(
        assessment.match_state,
        IdentityMatchState::Verified {
            volume_id: "VID-DRY".into()
        }
    );

    // mount_probe table must still have 0 rows.
    let probe_rows: i64 = ro
        .conn()
        .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
        .unwrap();
    assert_eq!(probe_rows, 0);
}

#[test]
fn review_item1_whitespace_identifiers_rejected_without_aliasing_or_overwriting() {
    let dir = tempdir().unwrap();
    let root_a = dir.path().join("disk_a");
    let root_b = dir.path().join("disk_b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();
    assert!(db.upsert_host(" h1 ", "Spaced PC", "windows").is_err());

    let ro_cfg = mk_storage(
        "disk",
        root_a.clone(),
        StorageTier::Hot,
        AccessMode::ReadOnly,
        BackupMode::None,
        Some("VID-1"),
    );
    let key = db.upsert_storage_config(&ro_cfg, false).unwrap();
    db.upsert_storage_mount("disk", "h1", &root_a).unwrap();

    // Attempting to register `" disk "` as managed must be REJECTED and must NOT overwrite `"disk"`.
    let spaced_cfg = mk_storage(
        " disk ",
        root_b.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("VID-1"),
    );
    assert!(matches!(
        db.upsert_storage_config(&spaced_cfg, false),
        Err(DbError::InvalidInput(ref m)) if m.contains("whitespace")
    ));
    assert_eq!(db.resolve_storage_key(" disk ").unwrap(), None);
    assert_eq!(db.resolve_storage_key("disk").unwrap(), Some(key));
    assert_eq!(db.list_storage_configs().unwrap().len(), 1);
    assert_eq!(
        db.get_storage_config("disk").unwrap().unwrap().access_mode,
        "read_only"
    );

    // Mount updates with padded storage_id or host_id must also be rejected and leave root_a intact.
    assert!(db.upsert_storage_mount(" disk ", "h1", &root_b).is_err());
    assert!(db.upsert_storage_mount("disk", " h1 ", &root_b).is_err());
    assert_eq!(
        db.get_storage_mount("disk", "h1")
            .unwrap()
            .unwrap()
            .root_path,
        root_a
    );
}

#[test]
fn review_item2_unknown_tier_backup_access_mode_and_inbox_policy_matrix() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("s");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(VOLUME_ID_FILENAME), "VID-S\n").unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();
    let cfg = mk_storage(
        "s1",
        root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("VID-S"),
    );
    db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("s1", "h1", &root).unwrap();

    let mutating = [
        StoragePolicy::ManagedWrite,
        StoragePolicy::MutableStorage,
        StoragePolicy::TierMove,
        StoragePolicy::ArchiveEvict,
        StoragePolicy::ConflictTarget,
        StoragePolicy::BackupWrite,
    ];

    // 1. Unknown tier, backup_mode, or access_mode must be rejected by ALL mutating policies.
    for (label, sql) in [
        ("unknown_tier", "UPDATE storage_config SET tier = 'unknown', backup_mode = 'none', access_mode = 'managed' WHERE id = 's1'"),
        ("unknown_backup_mode", "UPDATE storage_config SET tier = 'hot', backup_mode = 'unknown', access_mode = 'managed' WHERE id = 's1'"),
        ("unknown_access_mode", "UPDATE storage_config SET tier = 'hot', backup_mode = 'none', access_mode = 'unknown' WHERE id = 's1'"),
    ] {
        db.conn().execute(sql, []).unwrap();
        for policy in mutating {
            assert!(
                db.verify_live_for_operation(
                    "s1",
                    "h1",
                    policy,
                    IdentityRequirement::RequireVerified,
                    false,
                    false,
                )
                .is_err(),
                "{label} unexpectedly permitted {policy:?}"
            );
        }
    }

    // 2. Explicit Inbox behavior: writable for ManagedWrite/MutableStorage/ConflictTarget,
    //    but NOT a Hot/Warm/Archive TierMove, ArchiveEvict, or BackupWrite target.
    db.conn()
        .execute(
            "UPDATE storage_config SET tier = 'inbox', backup_mode = 'none', access_mode = 'managed' WHERE id = 's1'",
            [],
        )
        .unwrap();
    for allowed in [
        StoragePolicy::ReadSource,
        StoragePolicy::ManagedWrite,
        StoragePolicy::MutableStorage,
        StoragePolicy::ConflictTarget,
    ] {
        db.verify_live_for_operation(
            "s1",
            "h1",
            allowed,
            IdentityRequirement::RequireVerified,
            false,
            false,
        )
        .unwrap();
    }
    for denied in [
        StoragePolicy::TierMove,
        StoragePolicy::ArchiveEvict,
        StoragePolicy::BackupWrite,
    ] {
        assert!(
            db.verify_live_for_operation(
                "s1",
                "h1",
                denied,
                IdentityRequirement::RequireVerified,
                false,
                false,
            )
            .is_err(),
            "inbox unexpectedly permitted {denied:?}"
        );
    }
}

#[test]
fn review_item3_delayed_older_probe_discarded_and_preserves_newer_mismatch() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("drive");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(VOLUME_ID_FILENAME), "vol-a\n").unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();
    let cfg = mk_storage(
        "hot_1",
        root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("vol-a"),
    );
    db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("hot_1", "h1", &root).unwrap();

    // 1. Start probe A, read matching marker 'vol-a', delay recording.
    let ctx_a = db.begin_mount_probe("hot_1", "h1").unwrap();
    let obs_a = execute_fs_probe(&ctx_a).unwrap();
    assert_eq!(obs_a.detected_id.as_deref(), Some("vol-a"));

    // 2. Swap disk marker to 'vol-b', run probe B and record Mismatch.
    fs::write(root.join(VOLUME_ID_FILENAME), "vol-b\n").unwrap();
    let ctx_b = db.begin_mount_probe("hot_1", "h1").unwrap();
    let obs_b = execute_fs_probe(&ctx_b).unwrap();
    assert_eq!(obs_b.detected_id.as_deref(), Some("vol-b"));
    assert_eq!(
        db.record_mount_probe(&ctx_b, &obs_b).unwrap(),
        ProbeRecordOutcome::Recorded
    );

    // 3. Delayed save of probe A MUST be discarded as stale.
    assert_eq!(
        db.record_mount_probe(&ctx_a, &obs_a).unwrap(),
        ProbeRecordOutcome::DiscardedStale
    );

    // 4. Stored assessment must retain probe B's probe_id and Mismatch state.
    let current = db
        .inspect_mount_assessment("hot_1", "h1", None)
        .unwrap();
    assert_eq!(current.probe_id.as_deref(), Some(ctx_b.probe_id.as_str()));
    assert_eq!(
        current.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "vol-a".into(),
            detected_id: "vol-b".into(),
        }
    );
}

#[test]
fn review_item4_marker_registration_aborts_if_mount_path_changed_concurrently() {
    let dir = tempdir().unwrap();
    let root_a = dir.path().join("mount_a");
    let root_b = dir.path().join("mount_b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    fs::write(root_a.join(VOLUME_ID_FILENAME), "VID-A\n").unwrap();
    fs::write(root_b.join(VOLUME_ID_FILENAME), "VID-B\n").unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();
    let cfg = mk_storage(
        "s_race",
        root_a.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        None,
    );
    let key = db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("s_race", "h1", &root_a).unwrap();

    // Simulate concurrent mount path change between reading marker at root_a and committing.
    db.upsert_storage_mount("s_race", "h1", &root_b).unwrap();
    let err = db
        .commit_volume_id_if_mount_unchanged(key, "s_race", "h1", &root_a, "VID-A")
        .unwrap_err();
    assert!(
        err.to_string().contains("changed during marker registration"),
        "unexpected error: {err}"
    );
    assert_eq!(
        db.get_storage_config("s_race").unwrap().unwrap().volume_id,
        None
    );

    // Retrying from current mount (root_b) registers VID-B cleanly.
    let registered = db
        .register_volume_id_from_mount_marker("s_race", "h1")
        .unwrap();
    assert_eq!(registered, "VID-B");
    assert_eq!(
        db.get_storage_config("s_race")
            .unwrap()
            .unwrap()
            .volume_id
            .as_deref(),
        Some("VID-B")
    );
}

#[test]
fn rereview_clock_skew_future_probe_id_discarded_and_next_probe_succeeds() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("drive");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(VOLUME_ID_FILENAME), "vol-a\n").unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "PC", "windows").unwrap();
    let cfg = mk_storage(
        "hot_skew",
        root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("vol-a"),
    );
    db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("hot_skew", "h1", &root).unwrap();

    // 1. Start probe A before clock adjustment: simulate a +1 hour future-skewed
    //    probe_id and checked_at from another process, read marker 'vol-a', delay save.
    let mut ctx_a = db.begin_mount_probe("hot_skew", "h1").unwrap();
    let mut obs_a = execute_fs_probe(&ctx_a).unwrap();
    let future_id = "ffffffff-ffff-7fff-ffff-ffffffffffff".to_string();
    ctx_a.probe_id = future_id.clone();
    obs_a.probe_id = future_id;
    obs_a.checked_at += 3_600_000_000_000;

    // 2. Swap disk marker to 'vol-b' and run normal probe_mount_live (probe B) -> Mismatch.
    fs::write(root.join(VOLUME_ID_FILENAME), "vol-b\n").unwrap();
    let b = db.probe_mount_live("hot_skew", "h1", false).unwrap();
    assert_eq!(
        b.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "vol-a".into(),
            detected_id: "vol-b".into(),
        }
    );

    // 3. Delayed save of future-skewed probe A MUST be discarded as stale, leaving B intact.
    assert_eq!(
        db.record_mount_probe(&ctx_a, &obs_a).unwrap(),
        ProbeRecordOutcome::DiscardedStale
    );
    let after_a = db
        .inspect_mount_assessment("hot_skew", "h1", None)
        .unwrap();
    assert_eq!(after_a.probe_id, b.probe_id);
    assert_eq!(
        after_a.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "vol-a".into(),
            detected_id: "vol-b".into(),
        }
    );

    // 4. Subsequent normal probe_mount_live (probe C) MUST succeed without being blocked
    //    even after restoring the correct marker 'vol-a'.
    fs::write(root.join(VOLUME_ID_FILENAME), "vol-a\n").unwrap();
    let c = db.probe_mount_live("hot_skew", "h1", false).unwrap();
    assert_eq!(
        c.match_state,
        IdentityMatchState::Verified {
            volume_id: "vol-a".into()
        }
    );
    assert_ne!(c.probe_id, b.probe_id);

    // 5. Even if a lexicographically-larger future probe_id is already stored in DB,
    //    the next normal probe_mount_live still succeeds because CAS checks equality.
    db.conn()
        .execute(
            "UPDATE mount_probe SET probe_id = 'zzzz-future-clock-skew'
                 WHERE host_id = 'h1'",
            [],
        )
        .unwrap();
    let d = db.probe_mount_live("hot_skew", "h1", false).unwrap();
    assert_eq!(
        d.match_state,
        IdentityMatchState::Verified {
            volume_id: "vol-a".into()
        }
    );
    assert_ne!(d.probe_id.as_deref(), Some("zzzz-future-clock-skew"));
}

#[test]
fn rereview2_aba_retire_and_path_roundtrip_discard_stale_probe_across_two_connections() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("aba-catalog.db");
    let root_a = dir.path().join("mount_a");
    let root_b = dir.path().join("mount_b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    fs::write(root_a.join(VOLUME_ID_FILENAME), "vol-a\n").unwrap();
    fs::write(root_b.join(VOLUME_ID_FILENAME), "vol-b\n").unwrap();

    let conn_a = Database::create_new(&db_path).unwrap();
    conn_a.upsert_host("h1", "PC", "windows").unwrap();
    let cfg = mk_storage(
        "hot_aba",
        root_a.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("vol-a"),
    );
    conn_a.upsert_storage_config(&cfg, false).unwrap();
    conn_a.upsert_storage_mount("hot_aba", "h1", &root_a).unwrap();

    let conn_b = Database::open(&db_path).unwrap();

    // --- Case 1: Retire round-trip (true -> false) ABA ---
    let ctx_a1 = conn_a.begin_mount_probe("hot_aba", "h1").unwrap();
    let obs_a1 = execute_fs_probe(&ctx_a1).unwrap();
    assert_eq!(obs_a1.detected_id.as_deref(), Some("vol-a"));

    fs::write(root_a.join(VOLUME_ID_FILENAME), "vol-b\n").unwrap();
    let b1 = conn_b.probe_mount_live("hot_aba", "h1", false).unwrap();
    assert!(matches!(b1.match_state, IdentityMatchState::Mismatch { .. }));

    conn_b.set_storage_retired("hot_aba", true).unwrap();
    conn_b.set_storage_retired("hot_aba", false).unwrap();
    assert_eq!(
        conn_b
            .inspect_mount_assessment("hot_aba", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );

    assert_eq!(
        conn_a.record_mount_probe(&ctx_a1, &obs_a1).unwrap(),
        ProbeRecordOutcome::DiscardedStale
    );
    assert_eq!(
        conn_b
            .inspect_mount_assessment("hot_aba", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );

    let fresh_after_retire = conn_b.probe_mount_live("hot_aba", "h1", false).unwrap();
    assert_eq!(
        fresh_after_retire.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "vol-a".into(),
            detected_id: "vol-b".into(),
        }
    );

    // --- Case 2: Mount path round-trip (root_a -> root_b -> root_a) ABA ---
    // Reset to unobserved with marker 'vol-a' at root_a.
    fs::write(root_a.join(VOLUME_ID_FILENAME), "vol-a\n").unwrap();
    conn_b.set_storage_retired("hot_aba", true).unwrap();
    conn_b.set_storage_retired("hot_aba", false).unwrap();

    let ctx_a2 = conn_a.begin_mount_probe("hot_aba", "h1").unwrap();
    let obs_a2 = execute_fs_probe(&ctx_a2).unwrap();
    assert_eq!(obs_a2.detected_id.as_deref(), Some("vol-a"));

    fs::write(root_a.join(VOLUME_ID_FILENAME), "vol-b\n").unwrap();
    conn_b.probe_mount_live("hot_aba", "h1", false).unwrap();
    conn_b.upsert_storage_mount("hot_aba", "h1", &root_b).unwrap();
    conn_b.upsert_storage_mount("hot_aba", "h1", &root_a).unwrap();
    assert_eq!(
        conn_b
            .inspect_mount_assessment("hot_aba", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );

    assert_eq!(
        conn_a.record_mount_probe(&ctx_a2, &obs_a2).unwrap(),
        ProbeRecordOutcome::DiscardedStale
    );
    assert_eq!(
        conn_b
            .inspect_mount_assessment("hot_aba", "h1", None)
            .unwrap()
            .match_state,
        IdentityMatchState::Unobserved
    );

    let fresh_after_path = conn_b.probe_mount_live("hot_aba", "h1", false).unwrap();
    assert_eq!(
        fresh_after_path.match_state,
        IdentityMatchState::Mismatch {
            expected_id: "vol-a".into(),
            detected_id: "vol-b".into(),
        }
    );
}

#[test]
fn storage_key_lookup_preserves_missing_id_and_transaction_semantics() {
    let db = Database::open_in_memory().unwrap();
    assert_eq!(db.resolve_storage_key("new").unwrap(), None);
    assert!(matches!(
        lookup_storage_key(&db.conn, "new"),
        Err(rusqlite::Error::QueryReturnedNoRows)
    ));
    assert!(matches!(
        require_storage_key(&db.conn, "new"),
        Err(DbError::InvalidInput(msg)) if msg == "unknown storage 'new'"
    ));

    let tx = db.conn.unchecked_transaction().unwrap();
    tx.execute(
        "INSERT INTO storage_config(id,media_type,tier,created_at,updated_at,retired)
         VALUES('new','ssd','hot',1,1,0)",
        [],
    )
    .unwrap();
    let key = tx.last_insert_rowid();
    assert_eq!(require_storage_key(&tx, "new").unwrap(), key);
    assert_eq!(db.resolve_storage_key("new").unwrap(), Some(key));
    tx.rollback().unwrap();
    assert_eq!(db.resolve_storage_key("new").unwrap(), None);
}

#[test]
fn safe_rel_path_and_root_containment_reject_dangerous_paths() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("vault_root");
    fs::create_dir_all(root.join("2026/sub")).unwrap();
    fs::write(root.join("2026/sub/img.jpg"), b"ok").unwrap();
    fs::write(root.join("not_a_dir"), b"file").unwrap();

    // Valid relative paths
    validate_safe_rel_path("2026/sub/img.jpg").unwrap();
    let existing = ensure_path_contained_in_root(&root, "2026/sub/img.jpg", true).unwrap();
    assert_eq!(existing, root.join("2026/sub/img.jpg"));
    let non_existing_allowed =
        ensure_path_contained_in_root(&root, "2026/new_dir/img.jpg", false).unwrap();
    assert_eq!(non_existing_allowed, root.join("2026/new_dir/img.jpg"));
    assert!(ensure_path_contained_in_root(&root, "2026/new_dir/img.jpg", true).is_err());

    // Ancestor is a regular file rather than a directory
    assert!(ensure_path_contained_in_root(&root, "not_a_dir/child.jpg", false).is_err());

    // Non-existent root fails closed
    let missing_root = dir.path().join("missing_root");
    assert!(ensure_path_contained_in_root(&missing_root, "2026/img.jpg", false).is_err());

    // Dangerous rel_path patterns
    let long_path = "a".repeat(4097);
    let dangerous = [
        "",
        "/abs/path.jpg",
        "\\abs\\path.jpg",
        "2026\\a.jpg",
        "C:/Windows/win.ini",
        "2026/a\0b.jpg",
        ".",
        "..",
        "2026/./a.jpg",
        "2026/../escape.jpg",
        "2026//a.jpg",
        "2026/a.jpg/",
        long_path.as_str(),
    ];
    for bad in dangerous {
        assert!(
            validate_safe_rel_path(bad).is_err(),
            "expected validate_safe_rel_path to reject '{bad}'"
        );
        assert!(
            ensure_path_contained_in_root(&root, bad, false).is_err(),
            "expected ensure_path_contained_in_root to reject '{bad}'"
        );
    }
}
