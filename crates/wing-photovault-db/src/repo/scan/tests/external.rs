use super::*;

fn external_scan(
    db: &Database,
    storage: &str,
    root: &Path,
    paths: &[&str],
) -> (u64, Vec<crate::Relocation>) {
    let run = db.start_scan_run(storage, "full").unwrap();
    for path in paths {
        let (size, hash) = hash_file_blake3(&root.join(path)).unwrap();
        let name = path.rsplit('/').next().unwrap();
        let input = file_input(
            storage,
            path,
            name,
            name.trim_end_matches(".jpg"),
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            &hash,
            size,
            None,
        );
        db.upsert_scanned_batch(&[input], run).unwrap();
    }
    let result = db.reconcile_scan(storage, "pc", run, root).unwrap();
    db.finish_scan_run(
        &crate::ScanRunSummary {
            scan_run_id: run,
            status: "completed".into(),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    result
}

fn external_storage(db: &Database, id: &str, tier: &str, root: &Path) {
    let sk = seed_storage(db, id, tier, "managed");
    db.conn
        .execute(
            "UPDATE storage_config SET volume_id=id WHERE storage_key=?1",
            [sk],
        )
        .unwrap();
    seed_online_probe(db, sk, "pc", root.to_str().unwrap());
    db.conn
        .execute(
            "UPDATE mount_probe SET detected_id=?1 WHERE storage_key=?2",
            params![id, sk],
        )
        .unwrap();
    db.conn
        .execute(
            "UPDATE mount_probe SET checked_at=?1 WHERE storage_key=?2",
            params![crate::repo::time::now_utc_ns().unwrap(), sk],
        )
        .unwrap();
}

#[test]
fn external_directory_move_and_rename_keep_file_and_asset_ids() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db_path = root.join("catalog.db");
    let db = Database::create_new(&db_path).unwrap();
    seed_host(&db, "pc");
    external_storage(&db, "hot", "hot", root);
    fs::create_dir(root.join("a")).unwrap();
    fs::write(root.join("a/old.jpg"), b"original").unwrap();
    external_scan(&db, "hot", root, &["a/old.jpg"]);
    let ids = |db: &Database| {
        db.conn
            .query_row(
                "SELECT id,asset_id FROM files WHERE presence='present'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
    };
    let original = ids(&db);
    drop(db);
    let db = Database::open(&db_path).unwrap();
    fs::rename(root.join("a"), root.join("b")).unwrap();
    for path in ["b/old.jpg", "b/new.jpg"] {
        if path == "b/new.jpg" {
            fs::rename(root.join("b/old.jpg"), root.join(path)).unwrap();
        }
        let (missing, moves) = external_scan(&db, "hot", root, &[path]);
        assert_eq!(missing, 0);
        assert_eq!(moves.len(), 1);
        assert!(moves[0].reconciled);
        assert_eq!(ids(&db), original);
        assert!(external_scan(&db, "hot", root, &[path]).1.is_empty());
        assert_eq!(fs::read(root.join(path)).unwrap(), b"original");
    }
}

#[test]
fn external_ambiguous_links_and_changed_content_never_merge() {
    for case in ["duplicate", "hardlink", "changed", "existing"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = Database::open_in_memory().unwrap();
        seed_host(&db, "pc");
        external_storage(&db, "hot", "hot", root);
        fs::write(root.join("old.jpg"), b"original").unwrap();
        if case == "existing" {
            fs::copy(root.join("old.jpg"), root.join("copy.jpg")).unwrap();
            external_scan(&db, "hot", root, &["old.jpg", "copy.jpg"]);
        } else {
            external_scan(&db, "hot", root, &["old.jpg"]);
        }
        fs::rename(root.join("old.jpg"), root.join("new.jpg")).unwrap();
        let mut paths = vec!["new.jpg"];
        match case {
            "duplicate" => {
                fs::copy(root.join("new.jpg"), root.join("copy.jpg")).unwrap();
                paths.push("copy.jpg");
            }
            "existing" => paths.push("copy.jpg"),
            "hardlink" => fs::hard_link(root.join("new.jpg"), root.join("hidden.bin")).unwrap(),
            "changed" => fs::write(root.join("new.jpg"), b"modified").unwrap(),
            _ => unreachable!(),
        }
        let (missing, moves) = external_scan(&db, "hot", root, &paths);
        assert_eq!(missing, 1, "{case}");
        assert!(moves.iter().all(|m| !m.reconciled));
        assert!(root.join("new.jpg").exists());
    }
}

#[test]
fn external_backup_candidate_and_prune_recheck_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let file = dir.path().join("catalog.db");
    let mut db = Database::create_new(&file).unwrap().with_host("pc");
    seed_host(&db, "pc");
    external_storage(&db, "hot", "hot", &src);
    external_storage(&db, "backup", "backup", &dst);
    fs::write(src.join("old.jpg"), b"original").unwrap();
    fs::write(src.join("last.jpg"), b"last").unwrap();
    external_scan(&db, "hot", &src, &["last.jpg", "old.jpg"]);
    fs::copy(src.join("old.jpg"), dst.join("new.jpg")).unwrap();
    fs::rename(&src, dir.path().join("outside")).unwrap();
    fs::create_dir(&src).unwrap();
    assert_eq!(external_scan(&db, "hot", &src, &[]).0, 2);
    let (_, moves) = external_scan(&db, "backup", &dst, &["new.jpg"]);
    assert_eq!(moves.len(), 1);
    assert!(!moves[0].reconciled);
    let filter = crate::PruneMissingFilter::default();
    let generation = db.catalog_generation().unwrap();
    let preview = db.prune_missing(&filter, true).unwrap();
    assert_eq!(
        (preview.no_copy, preview.known_copy, preview.selected),
        (1, 1, 1)
    );
    assert_eq!(
        preview.samples[1].backup.as_deref(),
        Some("backup:/new.jpg")
    );
    assert_eq!(db.catalog_generation().unwrap(), generation);
    let other = Database::open(&file).unwrap();
    other
        .conn
        .execute("UPDATE mount_probe SET state='offline'", [])
        .unwrap();
    let held = db.prune_missing(&filter, false).unwrap();
    assert_eq!((held.unverified_only, held.deleted_files), (1, 0));
    assert_eq!(
        held.samples[1].unverified_reason.as_deref(),
        Some("storage offline")
    );
    other
        .conn
        .execute("UPDATE mount_probe SET state='online',checked_at=1", [])
        .unwrap();
    let stale = db.prune_missing(&filter, true).unwrap();
    assert_eq!(stale.unverified_only, 1);
    assert_eq!(
        stale.samples[1].unverified_reason.as_deref(),
        Some("storage probe outside 30-day window")
    );
    other
        .conn
        .execute(
            "UPDATE mount_probe SET checked_at=?1",
            [crate::repo::time::now_utc_ns().unwrap()],
        )
        .unwrap();
    other
        .conn
        .execute("UPDATE mount_probe SET detected_id=NULL", [])
        .unwrap();
    let missing = db.prune_missing(&filter, true).unwrap();
    assert_eq!(missing.unverified_only, 1);
    assert_eq!(
        missing.samples[1].unverified_reason.as_deref(),
        Some("volume marker missing")
    );
    other
        .conn
        .execute("UPDATE mount_probe SET detected_id='wrong'", [])
        .unwrap();
    let mismatch = db.prune_missing(&filter, false).unwrap();
    assert_eq!(mismatch.deleted_files, 0);
    assert_eq!(
        mismatch.samples[1].unverified_reason.as_deref(),
        Some("volume ID mismatch")
    );
    other
        .conn
        .execute("UPDATE mount_probe SET detected_id='backup'", [])
        .unwrap();
    let limited = db
        .prune_missing(
            &crate::PruneMissingFilter {
                max_delete: Some(1),
                sample_limit: Some(1),
                ..Default::default()
            },
            true,
        )
        .unwrap();
    assert_eq!(limited.samples[0].path, "hot:/old.jpg");
    let actual = db.prune_missing(&filter, false).unwrap();
    assert_eq!(actual.deleted_files, preview.selected);
    assert_eq!(actual.sample_paths, preview.sample_paths);
    assert_eq!(db.prune_missing(&filter, false).unwrap().deleted_files, 0);
    assert_eq!(
        db.prune_missing(
            &crate::PruneMissingFilter {
                include_unverified: true,
                ..filter
            },
            false
        )
        .unwrap()
        .deleted_files,
        1
    );
    assert_eq!(fs::read(dst.join("new.jpg")).unwrap(), b"original");
    assert_eq!(
        fs::read(dir.path().join("outside/last.jpg")).unwrap(),
        b"last"
    );
}

#[test]
fn external_destination_first_is_only_a_candidate_and_same_storage_copy_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let mut db = Database::open_in_memory().unwrap().with_host("pc");
    seed_host(&db, "pc");
    external_storage(&db, "hot", "hot", &src);
    external_storage(&db, "other", "hot", &dst);
    fs::write(src.join("old.jpg"), b"original").unwrap();
    external_scan(&db, "hot", &src, &["old.jpg"]);
    fs::copy(src.join("old.jpg"), dst.join("new.jpg")).unwrap();
    fs::rename(src.join("old.jpg"), src.join("local.jpg")).unwrap();
    external_scan(&db, "other", &dst, &["new.jpg"]);
    let (missing, moves) = external_scan(&db, "hot", &src, &["local.jpg"]);
    assert_eq!(missing, 1);
    assert!(moves.iter().any(|m| m.new_path == "other:/new.jpg"));
    assert!(moves.iter().all(|m| !m.reconciled));
    let report = db.prune_missing(&Default::default(), true).unwrap();
    assert_eq!(
        report.samples[0].other_storage.as_deref(),
        Some("other:/new.jpg")
    );
    assert_eq!(
        report.samples[0].same_storage.as_deref(),
        Some("hot:/local.jpg")
    );
}

#[test]
fn external_same_identity_and_stale_content_evidence_cannot_replace_original() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc");
    external_storage(&db, "hot", "hot", root);
    fs::write(root.join("old.jpg"), b"original").unwrap();
    external_scan(&db, "hot", root, &["old.jpg"]);
    fs::rename(root.join("old.jpg"), root.join("new.jpg")).unwrap();
    let run = db.start_scan_run("hot", "incremental").unwrap();
    let (size, hash) = hash_file_blake3(&root.join("new.jpg")).unwrap();
    let input = file_input(
        "hot",
        "new.jpg",
        "new.jpg",
        "new",
        ".jpg",
        MediaKind::Image,
        "jpg",
        FileRole::Original,
        &hash,
        size,
        None,
    );
    db.upsert_scanned_batch(&[input], run).unwrap();
    fs::write(root.join("new.jpg"), b"modified").unwrap();
    let (missing, moves) = db.reconcile_scan("hot", "pc", run, root).unwrap();
    assert_eq!(missing, 1);
    assert!(!moves[0].reconciled);
    assert_eq!(
        db.conn
            .query_row(
                "SELECT presence FROM files WHERE rel_path='new.jpg'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "unconfirmed"
    );
    assert_eq!(fs::read(root.join("new.jpg")).unwrap(), b"modified");
}

#[test]
fn missing_without_configured_volume_id_still_requires_recent_verified_copy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut db = Database::open_in_memory().unwrap().with_host("pc");
    seed_host(&db, "pc");
    let sk = seed_storage(&db, "nas", "hot", "managed");
    seed_online_probe(&db, sk, "pc", root.to_str().unwrap());
    db.conn
        .execute(
            "UPDATE mount_probe SET checked_at=?1",
            [crate::repo::time::now_utc_ns().unwrap()],
        )
        .unwrap();
    for name in ["old.jpg", "new.jpg"] {
        fs::write(root.join(name), b"original").unwrap();
    }
    external_scan(&db, "nas", root, &["old.jpg", "new.jpg"]);
    fs::rename(root.join("old.jpg"), root.join("outside.bin")).unwrap();
    external_scan(&db, "nas", root, &["new.jpg"]);
    let filter = crate::PruneMissingFilter::default();
    let preview = db.prune_missing(&filter, true).unwrap();
    assert_eq!((preview.known_copy, preview.selected), (1, 1));
    assert_eq!(
        preview.samples[0].same_storage.as_deref(),
        Some("nas:/new.jpg")
    );
    assert!(preview.samples[0].unverified_reason.is_none());
    db.conn
        .execute(
            "UPDATE files SET last_verified_at=NULL WHERE presence='present'",
            [],
        )
        .unwrap();
    let protected = db.prune_missing(&filter, false).unwrap();
    assert_eq!(protected.deleted_files, 0);
    assert_eq!(
        protected.samples[0].unverified_reason.as_deref(),
        Some("no valid verification timestamp")
    );
    external_scan(&db, "nas", root, &["new.jpg"]);
    assert_eq!(db.prune_missing(&filter, false).unwrap().deleted_files, 1);
    assert_eq!(fs::read(root.join("new.jpg")).unwrap(), b"original");
}

#[test]
fn missing_status_filters_before_counts_limits_and_deletion() {
    use crate::{MissingStatus::*, PruneMissingFilter};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut db = Database::open_in_memory().unwrap().with_host("pc");
    seed_host(&db, "pc");
    external_storage(&db, "hot", "hot", root);
    for (name, bytes) in [
        ("a", "lost"),
        ("b", "unknown"),
        ("c", "known"),
        ("d", "known"),
    ] {
        fs::write(root.join(format!("{name}.jpg")), bytes).unwrap();
    }
    external_scan(&db, "hot", root, &["a.jpg", "b.jpg", "c.jpg", "d.jpg"]);
    fs::rename(root.join("a.jpg"), root.join("outside.bin")).unwrap();
    fs::rename(root.join("b.jpg"), root.join("copy.jpg")).unwrap();
    fs::rename(root.join("c.jpg"), root.join("outside2.bin")).unwrap();
    fs::copy(root.join("copy.jpg"), root.join("copy2.jpg")).unwrap();
    external_scan(&db, "hot", root, &["d.jpg", "copy.jpg", "copy2.jpg"]);
    db.conn
        .execute(
            "UPDATE files SET last_verified_at=NULL WHERE rel_path LIKE 'copy%'",
            [],
        )
        .unwrap();
    let filter = |statuses| PruneMissingFilter {
        statuses,
        ..Default::default()
    };
    for (statuses, expected) in [
        (vec![Known], (1, 0, 0, 1)),
        (vec![Unverified], (0, 1, 0, 0)),
        (vec![Lost], (0, 0, 1, 0)),
        (vec![Protected], (0, 1, 1, 0)),
        (vec![Eligible, Known, Eligible], (1, 0, 0, 1)),
        (vec![Known, Unverified], (1, 1, 0, 1)),
    ] {
        let report = db.prune_missing(&filter(statuses), true).unwrap();
        assert_eq!(
            (
                report.known_copy,
                report.unverified_only,
                report.no_copy,
                report.selected
            ),
            expected
        );
        assert_eq!(report.total_missing, expected.0 + expected.1 + expected.2);
    }
    assert_eq!(
        db.prune_missing(&filter(vec![Lost]), false)
            .unwrap()
            .deleted_files,
        0
    );
    let request = PruneMissingFilter {
        include_unverified: true,
        max_delete: Some(1),
        sample_limit: Some(1),
        ..filter(vec![Unverified])
    };
    let preview = db.prune_missing(&request, true).unwrap();
    assert_eq!(preview.sample_paths, ["hot:/b.jpg"]);
    let actual = db.prune_missing(&request, false).unwrap();
    assert_eq!(actual.sample_paths, preview.sample_paths);
    assert_eq!(actual.deleted_files, 1);
    assert_eq!(
        db.prune_missing(&filter(vec![Eligible]), false)
            .unwrap()
            .deleted_files,
        1
    );
    assert_eq!(
        db.prune_missing(&Default::default(), true).unwrap().no_copy,
        1
    );
}

#[test]
fn reconcile_scan_with_control_interrupts_persists_partial_cache_and_resumes() {
    use crate::ReconcileOutcome;
    use std::ops::ControlFlow;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc");
    external_storage(&db, "nas", "hot", root);

    // Insert one unseen present file in a preceding completed scan run so we can verify
    // `sweep` does NOT mark it missing when reconcile is interrupted.
    let unseen_path = root.join("unseen.jpg");
    fs::write(&unseen_path, b"unseen-payload").unwrap();
    let (u_size, u_hash) = hash_file_blake3(&unseen_path).unwrap();
    let old_run = db.start_scan_run("nas", "full").unwrap();
    db.upsert_scanned_batch(
        &[file_input(
            "nas",
            "unseen.jpg",
            "unseen.jpg",
            "unseen",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            &u_hash,
            u_size,
            None,
        )],
        old_run,
    )
    .unwrap();
    db.finish_scan_run(
        &crate::ScanRunSummary {
            scan_run_id: old_run,
            status: "completed".into(),
            ..Default::default()
        },
        None,
    )
    .unwrap();

    let run = db.start_scan_run("nas", "incremental").unwrap();
    let mut batch = Vec::new();
    for i in 0..10 {
        let name = format!("img_{i:02}.jpg");
        let path = root.join(&name);
        fs::write(&path, format!("payload-{i:02}").as_bytes()).unwrap();
        let (size, hash) = hash_file_blake3(&path).unwrap();
        batch.push(file_input(
            "nas",
            &name,
            &name,
            name.trim_end_matches(".jpg"),
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            &hash,
            size,
            None,
        ));
    }
    db.upsert_scanned_batch(&batch, run).unwrap();

    // First reconcile: interrupt after 3 files are cached.
    let mut seen_totals_1 = Vec::new();
    let first = db
        .reconcile_scan_with_control("nas", "pc", run, root, |done, total| {
            seen_totals_1.push((done, total));
            if done == 3 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
    assert_eq!(first, ReconcileOutcome::Interrupted);
    assert_eq!(seen_totals_1.first().copied(), Some((0, 10)));
    assert_eq!(seen_totals_1.last().copied(), Some((3, 10)));

    let cached_after_first: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM scan_identity", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cached_after_first, 3);

    let missing_after_first: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE presence = 'missing'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(missing_after_first, 0, "sweep must not run on interrupt");

    // Second reconcile: resumes with only the remaining 7 uncached files.
    let mut seen_totals_2 = Vec::new();
    let second = db
        .reconcile_scan_with_control("nas", "pc", run, root, |done, total| {
            seen_totals_2.push((done, total));
            ControlFlow::Continue(())
        })
        .unwrap();
    match second {
        ReconcileOutcome::Completed { files_missing, .. } => {
            assert_eq!(files_missing, 1, "unseen.jpg should be swept on completion");
        }
        ReconcileOutcome::Interrupted => panic!("expected Completed on second reconcile"),
    }
    assert_eq!(seen_totals_2.first().copied(), Some((0, 7)));
    assert_eq!(seen_totals_2.last().copied(), Some((7, 7)));

    let cached_after_second: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM scan_identity", [], |r| r.get(0))
        .unwrap();
    assert_eq!(cached_after_second, 10);
}
