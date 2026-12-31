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
    let empty_map = db.select_verify_last_failed_by_file(&["s1", "s2"]).unwrap();
    assert!(empty_map.is_empty());
    let fast_staleness = db
        .select_storage_verify_staleness_batch(&["s1", "s2"], None, &empty_map)
        .unwrap();
    assert_eq!(fast_staleness["s1"].unattempted_count, 0);
    assert_eq!(fast_staleness["s1"].oldest_attempt_at_ns, Some(100));
    assert_eq!(fast_staleness["s2"].unattempted_count, 1);
    assert_eq!(fast_staleness["s2"].oldest_attempt_at_ns, None);
    let fast_cands = db
        .select_verify_candidates_with_attempts("s1", None, None, None, &empty_map)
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

    let scoped = db.select_verify_last_failed_by_file(&["s1", "s2"]).unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped.get(&f1), Some(&500));
    assert!(!scoped.contains_key(&f4));

    let staleness = db
        .select_storage_verify_staleness_batch(&["s1", "s2"], None, &scoped)
        .unwrap();
    assert_eq!(staleness["s1"].unattempted_count, 0);
    // f2 (200) is now older than f1's effective attempt (500)
    assert_eq!(staleness["s1"].oldest_attempt_at_ns, Some(200));
    assert_eq!(staleness["s2"].unattempted_count, 1);
    assert_eq!(staleness["s2"].oldest_attempt_at_ns, None);

    let ordered = db
        .select_verify_candidates_with_attempts("s1", None, None, None, &scoped)
        .unwrap();
    assert_eq!(
        ordered.iter().map(|c| c.file_id).collect::<Vec<_>>(),
        vec![f2, f1]
    );
    assert_eq!(ordered[1].last_attempted_at, Some(format_utc_ns(500)));
    assert_eq!(ordered[1].last_verified_at, Some(format_utc_ns(100)));

    let limited = db
        .select_verify_candidates_with_attempts("s1", None, None, Some(1), &scoped)
        .unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].file_id, f2);

    // Ensure s2 candidate list returns f3 with unattempted status
    let s2_cands = db
        .select_verify_candidates_with_attempts("s2", None, None, None, &scoped)
        .unwrap();
    assert_eq!(s2_cands.len(), 1);
    assert_eq!(s2_cands[0].file_id, f3);
    assert!(s2_cands[0].last_attempted_at.is_none());
}
