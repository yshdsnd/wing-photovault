use rusqlite::Connection;
use std::{fs, path::PathBuf};
use wing_photovault_db::Database;
mod fixtures;
use wing_photovault_migrate::import::import_catalog;

fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("old.db");
    let dst = dir.path().join("fresh.db");
    let old = fixtures::create_empty_canonical_v10(&src).unwrap();
    fixtures::populate_boundary_v10(&old).unwrap();
    drop(old);
    drop(Database::create_new(&dst).unwrap());
    Connection::open(&dst)
        .unwrap()
        .execute_batch(
            "INSERT INTO storage_config(id,media_type,tier,volume_id,created_at,updated_at,retired)
        VALUES('A_ssd','ssd','hot','VOL-SSD-1',1,1,0);",
        )
        .unwrap();
    (dir, src, dst)
}

#[test]
fn import_then_incremental_scan() {
    let (_dir, src, dst) = setup();
    let before = fs::read(&src).unwrap();
    let fresh = fs::read(&dst).unwrap();
    let preview = import_catalog(&src, &dst, true).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), fresh);
    let report = import_catalog(&src, &dst, false).unwrap();
    assert_eq!(report["unconfirmed"], preview["unconfirmed"]);
    assert!(report["unconfirmed"].as_u64().unwrap() > 0);
    assert_eq!(fs::read(&src).unwrap(), before);
    assert!(import_catalog(&src, &dst, false).is_err());
    let mut db = Database::open(&dst).unwrap();
    assert_eq!(db.count_present_copies_for_content(10, None).unwrap(), 0);
    let index = db.load_scan_index("A_ssd").unwrap();
    let path = "2025/IMG_0001.CR3";
    let mtime = 1740824430000000000;
    assert!(index.unchanged_id(path, 30000001, mtime).is_none());
    assert!(index.unchanged_id(path, 30000000, mtime + 1).is_none());
    let id = index.unchanged_id(path, 30000000, mtime).unwrap();
    let run = db.start_scan_run("A_ssd", "incremental").unwrap();
    db.touch_unchanged_files(&[id], run).unwrap();
    assert_eq!(db.status().unwrap().total_present_files, 1);
    assert_eq!(db.count_present_copies_for_content(10, None).unwrap(), 0);
    let c = Connection::open(&dst).unwrap();
    let result:(i64,String,i64,i64,String,bool)=c.query_row("SELECT rating,pick_status,is_favorite,hot_pinned,m.camera_model,f.last_verified_at IS NULL
      FROM files f JOIN assets a ON a.id=f.asset_id JOIN content_metadata m ON m.content_id=f.content_id WHERE f.id=?1",[id],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).unwrap();
    assert_eq!(result, (5, "picked".into(), 1, 1, "EOS R5".into(), true));
    db.record_verify_ok_batch(&[id]).unwrap();
    assert_eq!(db.count_present_copies_for_content(10, None).unwrap(), 1);
}

#[test]
fn pending_and_retained_are_only_reported() {
    let (dir, src, dst) = setup();
    let photo = dir.path().join("keep.jpg");
    fs::write(&photo, b"keep").unwrap();
    let old = Connection::open(&src).unwrap();
    old.execute_batch("UPDATE operation_journal SET state='planned' WHERE id=40;
        INSERT INTO trash_records(orig_storage_id,orig_rel_path,orig_role,trash_path,hash_algo,hash_hex,byte_size,reason,trashed_at)
        VALUES('A_ssd','old.jpg','original','trash/old.jpg','blake3','abc',4,'test','now');").unwrap();
    old.execute("INSERT INTO quarantine_records(file_id,content_id,orig_storage_id,orig_rel_path,orig_role,quarantine_path,hash_algo,hash_hex,byte_size,reason,quarantined_at)
        VALUES(30,10,'A_ssd','2025/IMG_0001.CR3','original',?1,'blake3','abc',4,'test','now')",[photo.to_str().unwrap()]).unwrap();
    drop(old);
    let report = import_catalog(&src, &dst, false).unwrap();
    assert_eq!(report["pending"][0]["id"], 40);
    assert_eq!(report["retained"][0]["path"], "trash/old.jpg");
    assert_eq!(report["retained"][1]["path"], photo.to_str().unwrap());
    assert_eq!(fs::read(photo).unwrap(), b"keep");
    let db = Connection::open(dst).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM files WHERE asset_id=100", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
}

#[test]
fn conflicting_owners_are_held_without_losing_independent_rows() {
    let (_dir, src, dst) = setup();
    let old = Connection::open(&src).unwrap();
    old.execute_batch(
        "UPDATE files SET asset_id=101 WHERE id=31;
        UPDATE files SET role='sidecar' WHERE content_id=10;",
    )
    .unwrap();
    drop(old);
    let report = import_catalog(&src, &dst, false).unwrap();
    assert!(report["rescan"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["reason"] == "conflict"
            && r["storage"] == "A_ssd"
            && r["path"] == "2025/IMG_0001.CR3"));
    let c = Connection::open(dst).unwrap();
    assert!(!c
        .prepare("SELECT 1 FROM contents WHERE id=10")
        .unwrap()
        .exists([])
        .unwrap());
    assert!(c
        .prepare("SELECT 1 FROM contents WHERE id=11")
        .unwrap()
        .exists([])
        .unwrap());
}

#[test]
fn invalid_targets_and_failed_imports_leave_no_partial_catalog() {
    let (_dir, src, dst) = setup();
    let before = fs::read(&src).unwrap();
    assert!(import_catalog(&src, &src, false).is_err());
    assert!(import_catalog(&dst, &src, false).is_err());
    assert_eq!(fs::read(&src).unwrap(), before);
    // A loose SQLite source can carry a value rejected by the STRICT destination
    // after the contents have already been written.
    let old = Connection::open(&src).unwrap();
    old.execute_batch("UPDATE assets SET rating='not a number' WHERE id=100")
        .unwrap();
    drop(old);
    let err = import_catalog(&src, &dst, false).unwrap_err();
    assert!(err.to_string().contains("rating"), "{err}");
    let c = Connection::open(&dst).unwrap();
    assert!(!c
        .prepare("SELECT 1 FROM contents")
        .unwrap()
        .exists([])
        .unwrap());
    drop(c);
    Database::validate_candidate(&dst).unwrap();
}

#[test]
fn a_stat_match_is_not_evidence_for_deleting_another_copy() {
    let (_dir, src, dst) = setup();
    Connection::open(&src)
        .unwrap()
        .execute_batch(
            "UPDATE files SET asset_id=100 WHERE id=31;
         UPDATE storages SET volume_id='NAS' WHERE id='b_nas';",
        )
        .unwrap();
    Connection::open(&dst)
        .unwrap()
        .execute_batch(
            "INSERT INTO storage_config(id,media_type,tier,volume_id,created_at,updated_at,retired)
        VALUES('b_nas','nas','backup','NAS',1,1,0);",
        )
        .unwrap();
    import_catalog(&src, &dst, false).unwrap();
    let mut db = Database::open(&dst).unwrap();
    let path = "2025/IMG_0001.CR3";
    let mut ids = vec![];
    for storage in ["A_ssd", "b_nas"] {
        let id = db
            .load_scan_index(storage)
            .unwrap()
            .unchanged_id(path, 30000000, 1740824430000000000)
            .unwrap();
        let run = db.start_scan_run(storage, "incremental").unwrap();
        db.touch_unchanged_files(&[id], run).unwrap();
        ids.push(id);
    }
    let count = |db: &Database| {
        db.resolve_delete_candidates(&ids[..1], &[], None, None)
            .unwrap()[0]
            .total_present_copies_of_content
    };
    assert_eq!(count(&db), 1);
    assert!(!db.has_verified_file_at("b_nas", path, None).unwrap());
    db.record_verify_ok_batch(&ids[1..]).unwrap();
    assert_eq!(count(&db), 2);
    assert!(db.has_verified_file_at("b_nas", path, None).unwrap());
}

#[test]
fn cli_progress_keeps_json_clean_and_honors_no_progress() {
    let (_dir, src, dst) = setup();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_wingpv-migrate"))
            .args(["--import", "--json"])
            .args(args)
            .arg(&src)
            .arg(&dst)
            .output()
            .unwrap()
    };
    for args in [&["--dry-run"][..], &["--dry-run", "--no-progress"], &[]] {
        let out = run(args);
        assert!(out.status.success(), "{out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["dry_run"], args.contains(&"--dry-run"));
        let stderr = String::from_utf8(out.stderr).unwrap();
        if args.contains(&"--no-progress") {
            assert!(stderr.is_empty());
        } else {
            for step in 1..=6 {
                assert!(stderr.contains(&format!("[{step}/6]")));
            }
            assert!(stderr.contains(if args.is_empty() {
                "インポート完了"
            } else {
                "予行完了"
            }));
            assert!(stderr.contains(&format!("実在確認待ち {} 件", report["unconfirmed"])));
        }
    }
    let failed = run(&[]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8(failed.stderr).unwrap();
    assert!(stderr.contains("Import failed"));
    assert!(!stderr.contains("完了"));
}

#[test]
fn retired_conversion_invocation_cannot_publish_or_update_a_database() {
    let (dir, src, dst) = setup();
    let unused = dir.path().join("unused.db");
    let original = fs::read(&dst).unwrap();
    for path in [&unused, &dst] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_wingpv-migrate"))
            .arg(&src)
            .arg(path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
    assert!(!unused.exists());
    assert_eq!(fs::read(dst).unwrap(), original);
}

#[test]
fn import_includes_wal_only_updates_without_touching_source() {
    let (dir, src, dst) = setup();
    let old = Connection::open(&src).unwrap();
    old.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    old.execute(
        "UPDATE files SET mtime_ns=123456789 WHERE content_id=10",
        [],
    )
    .unwrap();
    let wal = dir.path().join("old.db-wal");
    let shm = dir.path().join("old.db-shm");
    let bytes = || [&src, &wal, &shm].map(|p| fs::read(p).unwrap());
    let before = bytes();
    let empty = fs::read(&dst).unwrap();
    let preview = import_catalog(&src, &dst, true).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), empty);
    assert_eq!(bytes(), before);
    assert_eq!(
        import_catalog(&src, &dst, false).unwrap()["unconfirmed"],
        preview["unconfirmed"]
    );
    assert_eq!(bytes(), before);
    let db = Database::open(&dst).unwrap();
    let index = db.load_scan_index("A_ssd").unwrap();
    assert!(index
        .unchanged_id("2025/IMG_0001.CR3", 30000000, 123456789)
        .is_some());
}

#[test]
fn reject_source_journal_and_destination_sidecars() {
    for name in [
        "old.db-journal",
        "fresh.db-wal",
        "fresh.db-shm",
        "fresh.db-journal",
    ] {
        let (dir, src, dst) = setup();
        let before = fs::read(&dst).unwrap();
        let path = dir.path().join(name);
        fs::write(&path, b"untouched").unwrap();
        assert!(import_catalog(&src, &dst, false).is_err());
        assert_eq!(fs::read(&dst).unwrap(), before);
        assert_eq!(fs::read(path).unwrap(), b"untouched");
    }
}

#[test]
fn import_rejects_invalid_wal_and_aliases_without_writing() {
    let (dir, src, dst) = setup();
    let original = fs::read(&dst).unwrap();
    let old = fs::read(&src).unwrap();
    let wal = dir.path().join("old.db-wal");
    fs::write(&wal, b"closed copy required").unwrap();
    assert!(import_catalog(&src, &dst, false).is_err());
    assert_eq!(fs::read(wal).unwrap(), b"closed copy required");
    let alias = dir.path().join("alias.db");
    fs::hard_link(&src, &alias).unwrap();
    assert!(import_catalog(&alias, &dst, false).is_err());
    assert_eq!(fs::read(dst).unwrap(), original);
    assert_eq!(fs::read(src).unwrap(), old);
}

#[test]
fn summary_and_detailed_reports_are_separate() {
    let (dir, src, dst) = setup();
    let cwd = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_wingpv-migrate"))
            .current_dir(cwd.path())
            .args(["--import", "--no-progress"])
            .args(args)
            .arg(&src)
            .arg(&dst)
            .output()
            .unwrap()
    };
    let reports = || {
        fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("import-report-")
                    && p.extension().unwrap() == "json"
            })
            .collect::<Vec<_>>()
    };
    let original = fs::read(&dst).unwrap();
    for args in [&["--dry-run"][..], &[]] {
        let out = run(args);
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty());
        let text = String::from_utf8(out.stdout).unwrap();
        let dry = !args.is_empty();
        assert!(text.contains(if dry {
            "予行完了"
        } else {
            "インポート完了"
        }));
        assert_eq!(text.contains("wingpv scan"), !dry);
        let paths = reports();
        assert_eq!(paths.len(), if dry { 1 } else { 2 });
        let path = paths
            .iter()
            .find(|p| text.contains(&p.display().to_string()))
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(report["dry_run"], dry);
        assert!(text.contains(&format!("実在確認待ち）  {} 件", report["unconfirmed"])));
        for label in [
            "再スキャン対象",
            "未完了の操作",
            "ゴミ箱内のファイル",
            "隔離中のファイル",
            "処理時間",
        ] {
            assert!(text.contains(label));
        }
        if dry {
            assert_eq!(fs::read(&dst).unwrap(), original);
        }
    }
    assert!(!run(&[]).status.success());
    assert_eq!(reports().len(), 2);
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}
