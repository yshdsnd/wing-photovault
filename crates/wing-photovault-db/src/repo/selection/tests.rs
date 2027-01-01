use super::*;
use crate::Database;
use rusqlite::params;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageStatus, StorageTier};

fn storage(id: &str) -> StorageConfig {
    StorageConfig {
        id: id.into(),
        root: std::path::PathBuf::from(format!("/mnt/{id}")),
        media: MediaType::Ssd,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("pc-1".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

fn insert_file(db: &Database, storage_id: &str, rel_path: &str, last_verified_at: Option<i64>) -> i64 {
    let conn = db.conn();
    let sk: i64 = conn
        .query_row(
            "SELECT storage_key FROM storage_config WHERE id = ?1",
            params![storage_id],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
         VALUES ('blake3', ?1, 10, 'image', 'jpg', 100)",
        params![format!("hash-{storage_id}-{rel_path}")],
    )
    .unwrap();
    let cid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO files (storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                            content_id, role, presence, last_seen_at, last_verified_at, created_at, updated_at)
         VALUES (?1, ?2, ?2, 'stem', 'jpg', 10, 100, ?3, 'primary', 'present', 100, ?4, 100, 100)",
        params![sk, rel_path, cid, last_verified_at],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn insert_verify_failure(db: &Database, storage_id: &str, file_id: i64, created_at: i64) {
    db.conn()
        .execute(
            "INSERT INTO journal_history (op_group_id, op_type, state, src_storage_id, file_id, created_at, updated_at)
             VALUES ('g1', 'verify', 'failed', ?1, ?2, ?3, ?3)",
            params![storage_id, file_id, created_at],
        )
        .unwrap();
}

#[test]
fn verify_history_query_scopes_to_targets_and_orders_consistently() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    db.upsert_storage(&storage("s1"), "h1", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&storage("s2"), "h1", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&storage("other"), "h1", StorageStatus::Online)
        .unwrap();

    // s1: f1 (verified at 100, failed later at 500), f2 (verified at 200, never failed)
    let f1 = insert_file(&db, "s1", "a.jpg", Some(100));
    let f2 = insert_file(&db, "s1", "b.jpg", Some(200));
    // s2: f3 (unverified, never failed)
    let f3 = insert_file(&db, "s2", "c.jpg", None);
    // other: f4 (failed at 999) — must be excluded when querying ["s1", "s2"]
    let f4 = insert_file(&db, "other", "d.jpg", Some(50));

    // Fast path with empty history
    let empty_map = db.select_verify_last_failed_by_storage(&["s1", "s2"]).unwrap();
    assert!(empty_map.is_empty());
    let fast_staleness = db
        .select_storage_verify_staleness_batch(&["s1", "s2"], None, &empty_map)
        .unwrap();
    assert_eq!(fast_staleness["s1"].unattempted_count, 0);
    assert_eq!(fast_staleness["s1"].oldest_attempt_at_ns, Some(100));
    assert_eq!(fast_staleness["s2"].unattempted_count, 1);
    assert_eq!(fast_staleness["s2"].oldest_attempt_at_ns, None);
    let fast_cands = db
        .select_verify_candidates_with_attempts("s1", None, None, None, empty_map.get("s1"))
        .unwrap();
    assert_eq!(
        fast_cands.iter().map(|c| c.file_id).collect::<Vec<_>>(),
        vec![f1, f2]
    );
    assert_eq!(fast_cands[0].last_attempted_at, fast_cands[0].last_verified_at);

    // Record verify failures on s1/f1 (300, 500) and other/f4 (999)
    insert_verify_failure(&db, "s1", f1, 300);
    insert_verify_failure(&db, "s1", f1, 500);
    insert_verify_failure(&db, "other", f4, 999);

    let scoped = db.select_verify_last_failed_by_storage(&["s1", "s2"]).unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped.get("s1").and_then(|m| m.get(&f1)), Some(&500));
    // Clean storage s2 has no entry so it stays on the SQL LIMIT fast path.
    assert!(!scoped.contains_key("s2"));
    assert!(!scoped.contains_key("other"));

    let staleness = db
        .select_storage_verify_staleness_batch(&["s1", "s2"], None, &scoped)
        .unwrap();
    assert_eq!(staleness["s1"].unattempted_count, 0);
    // f2 (200) is now older than f1's effective attempt (500)
    assert_eq!(staleness["s1"].oldest_attempt_at_ns, Some(200));
    assert_eq!(staleness["s2"].unattempted_count, 1);
    assert_eq!(staleness["s2"].oldest_attempt_at_ns, None);

    let ordered = db
        .select_verify_candidates_with_attempts("s1", None, None, None, scoped.get("s1"))
        .unwrap();
    assert_eq!(
        ordered.iter().map(|c| c.file_id).collect::<Vec<_>>(),
        vec![f2, f1]
    );
    assert_eq!(ordered[1].last_attempted_at, Some(format_utc_ns(500)));
    assert_eq!(ordered[1].last_verified_at, Some(format_utc_ns(100)));

    let limited = db
        .select_verify_candidates_with_attempts("s1", None, None, Some(1), scoped.get("s1"))
        .unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].file_id, f2);
    assert_eq!(limited[0].last_attempted_at, ordered[0].last_attempted_at);

    // Ensure s2 candidate list returns f3 with unattempted status via the clean SQL LIMIT path
    let s2_cands = db
        .select_verify_candidates_with_attempts("s2", None, None, Some(1), scoped.get("s2"))
        .unwrap();
    assert_eq!(s2_cands.len(), 1);
    assert_eq!(s2_cands[0].file_id, f3);
    assert!(s2_cands[0].last_attempted_at.is_none());
}

#[test]
fn verify_candidates_bounded_top_n_matches_unbounded_sort() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    db.upsert_storage(&storage("s1"), "h1", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&storage("s2"), "h1", StorageStatus::Online)
        .unwrap();

    let mut s1_ids = Vec::new();
    for i in 0..25 {
        let verified_at = if i == 10 || i == 20 {
            None
        } else {
            Some(1000 + i * 10)
        };
        s1_ids.push(insert_file(&db, "s1", &format!("f_{i:02}.jpg"), verified_at));
    }
    // Fail file 0 (originally oldest verified) and file 10 (originally unattempted) to latest ts.
    insert_verify_failure(&db, "s1", s1_ids[0], 9000);
    insert_verify_failure(&db, "s1", s1_ids[10], 8500);

    // Healthy storage s2 with no failed verify entries
    let s2_a = insert_file(&db, "s2", "z.jpg", Some(200));
    let s2_b = insert_file(&db, "s2", "a.jpg", Some(100));

    let failed = db.select_verify_last_failed_by_storage(&["s1", "s2"]).unwrap();
    assert!(failed.contains_key("s1"));
    assert!(!failed.contains_key("s2"));

    let unbounded = db
        .select_verify_candidates_with_attempts("s1", None, None, None, failed.get("s1"))
        .unwrap();
    for lim in [1, 2, 5, 10, 25, 40] {
        let bounded = db
            .select_verify_candidates_with_attempts("s1", None, None, Some(lim), failed.get("s1"))
            .unwrap();
        let expected: Vec<(i64, Option<String>)> = unbounded
            .iter()
            .take(lim)
            .map(|c| (c.file_id, c.last_attempted_at.clone()))
            .collect();
        let actual: Vec<(i64, Option<String>)> = bounded
            .iter()
            .map(|c| (c.file_id, c.last_attempted_at.clone()))
            .collect();
        assert_eq!(actual, expected, "mismatch for limit={lim}");
    }

    let s2_top1 = db
        .select_verify_candidates_with_attempts("s2", None, None, Some(1), failed.get("s2"))
        .unwrap();
    assert_eq!(s2_top1.len(), 1);
    assert_eq!(s2_top1[0].file_id, s2_b);
    let s2_top2 = db
        .select_verify_candidates_with_attempts("s2", None, None, Some(2), failed.get("s2"))
        .unwrap();
    assert_eq!(
        s2_top2.iter().map(|c| c.file_id).collect::<Vec<_>>(),
        vec![s2_b, s2_a]
    );
}

#[test]
fn verify_candidates_with_usize_max_limit_does_not_overflow_or_overallocate() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    db.upsert_storage(&storage("dirty"), "h1", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&storage("clean"), "h1", StorageStatus::Online)
        .unwrap();

    let dirty_id = insert_file(&db, "dirty", "a.jpg", None);
    insert_verify_failure(&db, "dirty", dirty_id, 1000);
    let clean_id = insert_file(&db, "clean", "b.jpg", None);

    let failed = db
        .select_verify_last_failed_by_storage(&["dirty", "clean"])
        .unwrap();
    assert!(failed.contains_key("dirty"));
    assert!(!failed.contains_key("clean"));

    let dirty_rows = db
        .select_verify_candidates_with_attempts(
            "dirty",
            None,
            None,
            Some(usize::MAX),
            failed.get("dirty"),
        )
        .unwrap();
    assert_eq!(dirty_rows.len(), 1);
    assert_eq!(dirty_rows[0].file_id, dirty_id);
    assert_eq!(dirty_rows[0].last_attempted_at, Some(format_utc_ns(1000)));

    let clean_rows = db
        .select_verify_candidates_with_attempts(
            "clean",
            None,
            None,
            Some(usize::MAX),
            failed.get("clean"),
        )
        .unwrap();
    assert_eq!(clean_rows.len(), 1);
    assert_eq!(clean_rows[0].file_id, clean_id);
    assert!(clean_rows[0].last_attempted_at.is_none());
}
