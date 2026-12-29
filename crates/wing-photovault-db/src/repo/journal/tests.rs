use super::*;
use crate::model::JournalOpType;
use crate::repo::assets::CreateAssetInput;

fn seed_host(db: &Database, id: &str) {
    db.conn()
        .execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
                 VALUES (?1, 'Workstation', 'windows', 1000, 1000)",
            params![id],
        )
        .unwrap();
}

fn seed_storage(db: &Database, id: &str, tier: &str) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO storage_config (id, media_type, tier, created_at, updated_at, retired)
                 VALUES (?1, 'ssd', ?2, 1000, 1000, 0)",
            params![id, tier],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

fn seed_file(db: &Database, sk: i64, hash_hex: &str, rel_path: &str, asset_id: i64) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, 2048, 'image', 'jpg', 1000)",
            params![hash_hex],
        )
        .unwrap();
    let cid = db.conn().last_insert_rowid();
    db.assign_content_to_asset(cid, asset_id).unwrap();
    db.conn()
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', 2048, 1000, ?3, ?4, 'original', 'present', 1000, 1000)",
            params![sk, rel_path, cid, asset_id],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

#[allow(clippy::too_many_arguments)]
fn sample_input(
    group: &str,
    state: JournalState,
    host_id: Option<&str>,
    asset_id: Option<i64>,
    file_id: Option<i64>,
    src: Option<&str>,
    dst: Option<&str>,
    dst_path: Option<&str>,
) -> JournalEntryInput {
    JournalEntryInput {
        op_group_id: group.into(),
        op_type: JournalOpType::Backup,
        state,
        host_id: host_id.map(str::to_string),
        asset_id,
        file_id,
        src_storage_id: src.map(str::to_string),
        src_rel_path: Some("2026/a.jpg".into()),
        dst_storage_id: dst.map(str::to_string),
        dst_rel_path: dst_path.map(str::to_string),
        expected_algo: Some("blake3".into()),
        expected_hash: Some("deadbeef".into()),
        actual_hash: None,
        byte_size: Some(2048),
        error_message: None,
    }
}

#[test]
fn zero_and_multi_pending_transitions_match_partial_index_bidirectionally() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot");
    let sk_bak = seed_storage(&db, "bak_1", "backup");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let f1 = seed_file(&db, sk_hot, "j1111", "2026/a.jpg", a1.id);
    let f2 = seed_file(&db, sk_hot, "j2222", "2026/b.jpg", a2.id);

    // 0 pending initially: partial index and pending table both empty and consistent.
    let c0 = db.verify_journal_pending_consistency().unwrap();
    assert!(c0.is_consistent());
    assert!(c0.open_history_ids.is_empty());
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // Start 2 operations (planned): both appear in journal_open AND journal_pending with resolved storage keys.
    let id1 = db
        .insert_journal_entry(&sample_input(
            "grp-1",
            JournalState::Planned,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/a.jpg"),
        ))
        .unwrap();
    let id2 = db
        .insert_journal_entry(&sample_input(
            "grp-1",
            JournalState::Planned,
            Some("pc-1"),
            Some(a2.id),
            Some(f2),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/b.jpg"),
        ))
        .unwrap();

    let c_open = db.verify_journal_pending_consistency().unwrap();
    assert!(c_open.is_consistent());
    assert_eq!(c_open.open_history_ids, vec![id2, id1]);
    assert_eq!(c_open.pending_ids, vec![id2, id1]);

    let pend_rows = db.list_pending_journal(None).unwrap();
    assert_eq!(pend_rows.len(), 2);
    assert_eq!(pend_rows[1].id, id1);
    assert_eq!(pend_rows[1].src_key, Some(sk_hot));
    assert_eq!(pend_rows[1].dst_key, Some(sk_bak));

    // Progress id1: planned -> copied -> verified (stays in journal_pending & journal_open).
    db.update_journal_state(id1, JournalState::Copied, None, None)
        .unwrap();
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    db.update_journal_state(id1, JournalState::Verified, Some("deadbeef"), None)
        .unwrap();
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());

    // Fail id2: removed from journal_pending, kept in journal_history as 'failed' for review.
    db.update_journal_state(id2, JournalState::Failed, None, Some("disk timeout"))
        .unwrap();
    let c_after_fail = db.verify_journal_pending_consistency().unwrap();
    assert!(c_after_fail.is_consistent());
    assert_eq!(c_after_fail.open_history_ids, vec![id1]);
    assert_eq!(db.list_failed_journal_ids_by_group("grp-1").unwrap(), vec![id2]);

    // Commit id1: removed from journal_pending, 0 pending left!
    db.update_journal_state(id1, JournalState::Committed, None, None)
        .unwrap();
    let c_done = db.verify_journal_pending_consistency().unwrap();
    assert!(c_done.is_consistent());
    assert!(c_done.open_history_ids.is_empty());
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // Retry id2 with a NEW journal ID (committed for same dst) automatically marks failed id2 as 'resolved'!
    let id3 = db
        .insert_journal_entry(&sample_input(
            "grp-2",
            JournalState::Committed,
            Some("pc-1"),
            Some(a2.id),
            Some(f2),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/b.jpg"),
        ))
        .unwrap();
    assert!(id3 > id2);
    let row2 = db.get_journal_entry(id2).unwrap().unwrap();
    assert_eq!(row2.state, "resolved");
    assert!(row2
        .error_message
        .as_deref()
        .unwrap()
        .contains("resolved by subsequent committed copy"));
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn guards_double_resume_pending_fk_deletion_and_unknown_storage() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot");
    seed_storage(&db, "bak_1", "backup");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let f1 = seed_file(&db, sk_hot, "g1111", "2026/g.jpg", a1.id);

    // 1. Unknown dst_storage_id MUST be rejected Fail Closed for open entry (nothing inserted).
    assert!(db
        .insert_journal_entry(&sample_input(
            "grp-bad",
            JournalState::Planned,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("no_such_storage"),
            Some("2026/g.jpg"),
        ))
        .is_err());
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.list_journal_entries(&JournalFilter::default()).unwrap().is_empty());

    // 2. While pending, deleting referenced file/asset/host/storage is blocked by journal_pending FKs!
    let id1 = db
        .insert_journal_entry(&sample_input(
            "grp-live",
            JournalState::Planned,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/g.jpg"),
        ))
        .unwrap();
    assert!(db.conn().execute("DELETE FROM files WHERE id = ?1", params![f1]).is_err());
    assert!(db.conn().execute("DELETE FROM hosts WHERE id = 'pc-1'", []).is_err());

    // 3. Backward state rewind (copied -> planned) MUST be refused.
    db.update_journal_state(id1, JournalState::Copied, None, None)
        .unwrap();
    assert!(db
        .update_journal_state(id1, JournalState::Planned, None, None)
        .is_err());

    // 4. Commit releases pending FK; double-resume (committed -> planned/committed) MUST be refused!
    db.update_journal_state(id1, JournalState::Committed, None, None)
        .unwrap();
    assert!(db
        .update_journal_state(id1, JournalState::Planned, None, None)
        .is_err());
    assert!(db
        .update_journal_state(id1, JournalState::Committed, None, None)
        .is_err());

    // 5. After terminal transition, deleting the file succeeds while journal_history preserves the snapshot!
    db.conn()
        .execute("DELETE FROM files WHERE id = ?1", params![f1])
        .unwrap();
    let hist = db.get_journal_entry(id1).unwrap().unwrap();
    assert_eq!(hist.file_id, Some(f1));
    assert_eq!(hist.state, "committed");

    // 6. Failed entry cannot be reopened to planned/committed, only resolved/ignored.
    let id_fail = db
        .insert_journal_entry(&sample_input(
            "grp-fail",
            JournalState::Failed,
            Some("pc-1"),
            Some(a1.id),
            None,
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/fail.jpg"),
        ))
        .unwrap();
    assert!(db
        .update_journal_state(id_fail, JournalState::Planned, None, None)
        .is_err());
    assert!(db
        .update_journal_state(id_fail, JournalState::Committed, None, None)
        .is_err());
    db.update_journal_state(id_fail, JournalState::Ignored, None, Some("reviewed"))
        .unwrap();
    assert_eq!(db.get_journal_entry(id_fail).unwrap().unwrap().state, "ignored");
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn review_p1_resolve_prior_failed_requires_matching_op_type_algo_and_content_hash() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot");
    seed_storage(&db, "bak_1", "backup");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let f1 = seed_file(&db, sk_hot, "p1hash", "2026/a.jpg", a1.id);

    // Group A: failed backup of content 'deadbeef' to bak_1/2026/a.jpg.
    let fail_a = db
        .insert_journal_entry(&sample_input(
            "grp-A",
            JournalState::Failed,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/a.jpg"),
        ))
        .unwrap();

    // 1. Direct Committed insert with DIFFERENT content ('cafebabe') reusing the same path
    //    MUST NOT resolve Group A's failed entry!
    let mut diff_direct = sample_input(
        "grp-B-direct",
        JournalState::Committed,
        Some("pc-1"),
        Some(a1.id),
        Some(f1),
        Some("hot_1"),
        Some("bak_1"),
        Some("2026/a.jpg"),
    );
    diff_direct.expected_hash = Some("cafebabe".into());
    diff_direct.actual_hash = Some("cafebabe".into());
    db.insert_journal_entry(&diff_direct).unwrap();
    assert_eq!(db.get_journal_entry(fail_a).unwrap().unwrap().state, "failed");
    assert_eq!(db.list_failed_journal_ids_by_group("grp-A").unwrap(), vec![fail_a]);

    // 2. State transition (Planned -> Committed) with DIFFERENT content reusing the same path
    //    MUST ALSO NOT resolve Group A's failed entry!
    let mut diff_open = diff_direct.clone();
    diff_open.op_group_id = "grp-B-update".into();
    diff_open.state = JournalState::Planned;
    diff_open.actual_hash = None;
    let open_diff_id = db.insert_journal_entry(&diff_open).unwrap();
    db.update_journal_state(open_diff_id, JournalState::Committed, Some("cafebabe"), None)
        .unwrap();
    assert_eq!(db.get_journal_entry(fail_a).unwrap().unwrap().state, "failed");

    // 3. Same content ('deadbeef') via state transition (Planned -> Committed) DOES resolve Group A!
    let retry_open = sample_input(
        "grp-A-retry-update",
        JournalState::Planned,
        Some("pc-1"),
        Some(a1.id),
        Some(f1),
        Some("hot_1"),
        Some("bak_1"),
        Some("2026/a.jpg"),
    );
    let retry_id = db.insert_journal_entry(&retry_open).unwrap();
    db.update_journal_state(retry_id, JournalState::Committed, Some("deadbeef"), None)
        .unwrap();
    assert_eq!(db.get_journal_entry(fail_a).unwrap().unwrap().state, "resolved");
    assert!(db.list_failed_journal_ids_by_group("grp-A").unwrap().is_empty());

    // 4. Direct Committed insert with same op_type + algo + hash also resolves a new failed entry,
    //    while different op_type does NOT.
    let fail_c = db
        .insert_journal_entry(&sample_input(
            "grp-C",
            JournalState::Failed,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/c.jpg"),
        ))
        .unwrap();
    let mut wrong_op = sample_input(
        "grp-C-wrong-op",
        JournalState::Committed,
        Some("pc-1"),
        Some(a1.id),
        Some(f1),
        Some("hot_1"),
        Some("bak_1"),
        Some("2026/c.jpg"),
    );
    wrong_op.op_type = JournalOpType::Move;
    db.insert_journal_entry(&wrong_op).unwrap();
    assert_eq!(db.get_journal_entry(fail_c).unwrap().unwrap().state, "failed");

    let right_direct = sample_input(
        "grp-C-right-direct",
        JournalState::Committed,
        Some("pc-1"),
        Some(a1.id),
        Some(f1),
        Some("hot_1"),
        Some("bak_1"),
        Some("2026/c.jpg"),
    );
    db.insert_journal_entry(&right_direct).unwrap();
    assert_eq!(db.get_journal_entry(fail_c).unwrap().unwrap().state, "resolved");
}

#[test]
fn review_p2_terminal_transition_fails_closed_if_pending_row_missing_and_allows_failed_resolution() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot");
    seed_storage(&db, "bak_1", "backup");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let f1 = seed_file(&db, sk_hot, "p2hash", "2026/p2.jpg", a1.id);

    // 1. Insert open entry, then simulate corruption by deleting only the journal_pending row.
    let id_open = db
        .insert_journal_entry(&sample_input(
            "grp-corrupt",
            JournalState::Planned,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/p2.jpg"),
        ))
        .unwrap();
    db.conn()
        .execute("DELETE FROM journal_pending WHERE id = ?1", params![id_open])
        .unwrap();
    assert!(!db.verify_journal_pending_consistency().unwrap().is_consistent());

    // Terminal transition MUST fail closed and roll back journal_history so inconsistency remains visible!
    let err = db
        .update_journal_state(id_open, JournalState::Committed, Some("deadbeef"), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing its journal_pending row"), "got: {err}");
    assert_eq!(db.get_journal_entry(id_open).unwrap().unwrap().state, "planned");
    assert!(!db.verify_journal_pending_consistency().unwrap().is_consistent());

    // 2. Legitimate terminal review transitions (failed -> resolved / ignored) with no pending row MUST succeed.
    let id_f1 = db
        .insert_journal_entry(&sample_input(
            "grp-f1",
            JournalState::Failed,
            Some("pc-1"),
            Some(a1.id),
            None,
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/f1.jpg"),
        ))
        .unwrap();
    let id_f2 = db
        .insert_journal_entry(&sample_input(
            "grp-f2",
            JournalState::Failed,
            Some("pc-1"),
            Some(a1.id),
            None,
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/f2.jpg"),
        ))
        .unwrap();
    db.update_journal_state(id_f1, JournalState::Resolved, None, Some("manually fixed"))
        .unwrap();
    db.update_journal_state(id_f2, JournalState::Ignored, None, Some("accepted"))
        .unwrap();
    assert_eq!(db.get_journal_entry(id_f1).unwrap().unwrap().state, "resolved");
    assert_eq!(db.get_journal_entry(id_f2).unwrap().unwrap().state, "ignored");
}

#[test]
fn journal_builder_and_tx_resolution_helpers_preserve_fields_and_pending_consistency() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot");
    let _sk_bak = seed_storage(&db, "bak_1", "backup");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let f1 = seed_file(&db, sk_hot, "b1111", "2026/b.jpg", a1.id);

    let planned = JournalEntryInput::new("grp-b1", JournalOpType::Backup, JournalState::Planned)
        .with_host("pc-1")
        .with_asset_id(Some(a1.id))
        .with_file_id(Some(f1))
        .with_src(Some("hot_1".into()), Some("2026/b.jpg".into()))
        .with_dst(Some("bak_1".into()), Some("2026/b.jpg".into()))
        .with_expected_hash("blake3", Some("abcd".into()))
        .with_byte_size(2048);

    let failed_by_id = planned
        .clone()
        .with_dst(Some("bak_1".into()), Some("2026/b1.jpg".into()))
        .finish_failed(None, Some("disk full".into()));
    let failed_by_src = planned
        .clone()
        .with_dst(Some("bak_1".into()), Some("2026/b2.jpg".into()))
        .finish_failed(None, None);
    let committed_from_builder = planned
        .clone()
        .with_dst(Some("bak_1".into()), Some("2026/b3.jpg".into()))
        .finish_committed(Some("abcd".into()));

    let j_planned = db.insert_journal_entry(&planned).unwrap();
    let j_failed_1 = db.insert_journal_entry(&failed_by_id).unwrap();
    let j_failed_2 = db.insert_journal_entry(&failed_by_src).unwrap();
    let j_committed = db.insert_journal_entry(&committed_from_builder).unwrap();

    assert_eq!(db.count_pending_journal().unwrap(), 1);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    let committed_row = db.get_journal_entry(j_committed).unwrap().unwrap();
    assert_eq!(committed_row.state, "committed");
    assert_eq!(committed_row.actual_hash.as_deref(), Some("abcd"));
    assert_eq!(committed_row.error_message, None);

    // Commit planned entry and resolve failed entries inside a single transaction
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate).unwrap();
    let now = now_utc_ns().unwrap();
    commit_journal_in_tx(&tx, j_planned, Some("abcd"), now).unwrap();
    assert_eq!(
        resolve_failed_journal_by_id_in_tx(&tx, j_failed_1, "fixed by id", now).unwrap(),
        1
    );
    assert_eq!(
        resolve_failed_journals_for_src_in_tx(
            &tx,
            "hot_1",
            "2026/b.jpg",
            Some(j_planned),
            "fixed by src",
            now,
        )
        .unwrap(),
        1
    );
    tx.commit().unwrap();

    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());

    let r1 = db.get_journal_entry(j_failed_1).unwrap().unwrap();
    assert_eq!(r1.state, "resolved");
    assert_eq!(r1.error_message.as_deref(), Some("disk full | fixed by id"));

    let r2 = db.get_journal_entry(j_failed_2).unwrap().unwrap();
    assert_eq!(r2.state, "resolved");
    assert_eq!(r2.error_message.as_deref(), Some("fixed by src"));
}

#[test]
fn journal_op_type_import_parses_legacy_ingest_and_filters_both() {
    assert_eq!(JournalOpType::Import.as_str(), "import");
    assert_eq!(
        JournalOpType::parse_str("import"),
        Some(JournalOpType::Import)
    );
    assert_eq!(
        JournalOpType::parse_str("ingest"),
        Some(JournalOpType::Import)
    );
    assert_eq!(
        serde_json::from_str::<JournalOpType>(r#""ingest""#).unwrap(),
        JournalOpType::Import
    );
    assert_eq!(
        serde_json::to_string(&JournalOpType::Import).unwrap(),
        r#""import""#
    );

    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    seed_storage(&db, "hot_1", "hot");

    let mut imp_entry = sample_input(
        "import-1",
        JournalState::Committed,
        Some("pc-1"),
        None,
        None,
        None,
        Some("hot_1"),
        Some("2026/new.jpg"),
    );
    imp_entry.op_type = JournalOpType::Import;
    let id_new = db.insert_journal_entry(&imp_entry).unwrap();

    let mut legacy_entry = sample_input(
        "ingest-1",
        JournalState::Committed,
        Some("pc-1"),
        None,
        None,
        None,
        Some("hot_1"),
        Some("2026/old.jpg"),
    );
    legacy_entry.op_type = JournalOpType::Import;
    let id_legacy = db.insert_journal_entry(&legacy_entry).unwrap();
    db.conn()
        .execute(
            "UPDATE journal_history SET op_type = 'ingest' WHERE id = ?1",
            params![id_legacy],
        )
        .unwrap();

    let mut backup_entry = sample_input(
        "backup-1",
        JournalState::Committed,
        Some("pc-1"),
        None,
        None,
        None,
        Some("hot_1"),
        Some("2026/bak.jpg"),
    );
    backup_entry.op_type = JournalOpType::Backup;
    db.insert_journal_entry(&backup_entry).unwrap();

    let import_rows = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("import".to_string()),
            ..Default::default()
        })
        .unwrap();
    let import_ids: Vec<i64> = import_rows.iter().map(|r| r.id).collect();
    assert_eq!(import_ids, vec![id_legacy, id_new]);

    let legacy_only = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("ingest".to_string()),
            ..Default::default()
        })
        .unwrap();
    let legacy_ids: Vec<i64> = legacy_only.iter().map(|r| r.id).collect();
    assert_eq!(legacy_ids, vec![id_legacy]);
}
