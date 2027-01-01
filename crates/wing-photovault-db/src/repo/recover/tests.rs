use super::*;
use std::io::Write;
use std::path::Path;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};
use wing_photovault_core::volume::VOLUME_ID_FILENAME;

#[derive(Default)]
struct RecoverTestHooks<'a> {
    before_apply_entry: Option<&'a dyn Fn(i64)>,
    force_missing_file_identity: bool,
}

impl Database {
    fn recover_journal_with_hook(
        &self,
        req: &RecoverRequest<'_>,
        hooks: &RecoverTestHooks<'_>,
    ) -> DbResult<RecoverReport> {
        self.recover_journal_inner(
            req,
            hooks.before_apply_entry,
            hooks.force_missing_file_identity,
        )
    }
}

fn write_volume_id_marker(root: &Path, volume_id: &str) -> std::io::Result<()> {
    fs::write(root.join(VOLUME_ID_FILENAME), format!("{volume_id}\n"))
}

fn mk_storage(id: &str, root: PathBuf, tier: StorageTier, volume_id: &str) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root,
        media: MediaType::Nvme,
        tier,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some(format!("dom-{id}")),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: Some(volume_id.to_string()),
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

fn seed_env() -> (tempfile::TempDir, Database, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let db = Database::create_new(&db_path).unwrap();
    db.upsert_host("h1", "MainPC", "windows").unwrap();

    let src_root = dir.path().join("src_hot");
    let dst_root = dir.path().join("dst_archive");
    fs::create_dir_all(&src_root).unwrap();
    fs::create_dir_all(&dst_root).unwrap();
    write_volume_id_marker(&src_root, "VOL-SRC").unwrap();
    write_volume_id_marker(&dst_root, "VOL-DST").unwrap();

    let src_cfg = mk_storage("hot", src_root.clone(), StorageTier::Hot, "VOL-SRC");
    db.upsert_storage_config(&src_cfg, false).unwrap();
    db.upsert_storage_mount("hot", "h1", &src_root).unwrap();

    let dst_cfg = mk_storage("archive", dst_root.clone(), StorageTier::Archive, "VOL-DST");
    db.upsert_storage_config(&dst_cfg, false).unwrap();
    db.upsert_storage_mount("archive", "h1", &dst_root).unwrap();

    (dir, db, src_root, dst_root)
}

fn seed_file_record(
    db: &Database,
    storage_id: &str,
    rel_path: &str,
    bytes: &[u8],
) -> (i64, i64, i64, String) {
    let hash = blake3::hash(bytes).to_hex().to_string();
    let sk = db.resolve_storage_key(storage_id).unwrap().unwrap();
    let now = 1_700_000_000_000_000_000i64;
    db.conn()
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, ?2, 'photo', 'jpeg', ?3)",
            params![hash, bytes.len() as i64, now],
        )
        .unwrap();
    let cid = db.conn().last_insert_rowid();
    db.conn()
        .execute(
            "INSERT INTO assets (created_at, updated_at, public_id) VALUES (?1, ?1, ?2)",
            params![now, format!("pub-{cid}")],
        )
        .unwrap();
    let aid = db.conn().last_insert_rowid();
    db.conn()
        .execute(
            "INSERT INTO asset_contents (asset_id, content_id) VALUES (?1, ?2)",
            params![aid, cid],
        )
        .unwrap();
    let (fname, fstem, ext) = split_rel_path_parts(rel_path);
    db.conn()
        .execute(
            "INSERT INTO files (storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, content_id, asset_id, role, presence, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'original', 'present', ?7, ?7)",
            params![sk, rel_path, fname, fstem, ext, bytes.len() as i64, now, cid, aid],
        )
        .unwrap();
    let fid = db.conn().last_insert_rowid();
    (aid, cid, fid, hash)
}

#[allow(clippy::too_many_arguments)]
fn insert_open_journal(
    db: &Database,
    op_type: JournalOpType,
    state: JournalState,
    aid: Option<i64>,
    fid: Option<i64>,
    src: Option<(&str, &str)>,
    dst: Option<(&str, &str)>,
    hash: &str,
    size: i64,
) -> i64 {
    let input = crate::model::JournalEntryInput {
        op_group_id: "grp-test".to_string(),
        op_type,
        state,
        host_id: Some("h1".to_string()),
        asset_id: aid,
        file_id: fid,
        src_storage_id: src.map(|(s, _)| s.to_string()),
        src_rel_path: src.map(|(_, p)| p.to_string()),
        dst_storage_id: dst.map(|(s, _)| s.to_string()),
        dst_rel_path: dst.map(|(_, p)| p.to_string()),
        expected_algo: Some("blake3".to_string()),
        expected_hash: Some(hash.to_string()),
        actual_hash: (state == JournalState::Verified).then(|| hash.to_string()),
        byte_size: Some(size),
        error_message: None,
    };
    db.insert_journal_entry(&input).unwrap()
}

#[test]
fn d10b_move_verified_after_source_removal_finalizes_and_is_idempotent() {
    let (dir, db, _src_root, dst_root) = seed_env();
    let data = b"MOVE-VERIFIED-PAYLOAD";
    let (aid, _cid, fid, hash) = seed_file_record(&db, "hot", "a.jpg", data);

    // Simulate abrupt crash right after source removal and before DB commit:
    // src file is gone, dst file is written and verified, journal stays `verified` + pending.
    fs::write(dst_root.join("a.jpg"), data).unwrap();
    let jid = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "a.jpg")),
        Some(("archive", "a.jpg")),
        &hash,
        data.len() as i64,
    );
    drop(db);

    // Reopen DB (simulating fresh process after crash without cleanup).
    let db2 = Database::open(&dir.path().join("catalog.db")).unwrap();
    assert!(!db2.check_journal_health().unwrap().ready);

    // dry-run must NOT mutate DB or mount_probe.
    let mut dry_req = RecoverRequest::new("h1");
    dry_req.dry_run = true;
    dry_req.identity_req = IdentityRequirement::RequireVerified;
    let dry_rep = db2.recover_journal(&dry_req).unwrap();
    assert_eq!(dry_rep.entries.len(), 1);
    assert_eq!(dry_rep.entries[0].action, RecoverAction::FinalizedCommitted);
    assert!(!dry_rep.readiness_after.ready);
    let probe_cnt: i64 = db2
        .conn()
        .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
        .unwrap();
    assert_eq!(probe_cnt, 0);

    // Actual recover finalizes move atomically, preserving file ID and Asset ID.
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.identity_req = IdentityRequirement::RequireVerified;
    let rep = db2.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::FinalizedCommitted);
    assert!(rep.readiness_after.ready);
    assert_eq!(db2.count_pending_journal().unwrap(), 0);

    let (st_id, rel, got_aid): (String, String, i64) = db2
        .conn()
        .query_row(
            "SELECT sc.id, f.rel_path, f.asset_id FROM files f JOIN storage_config sc ON sc.storage_key = f.storage_key WHERE f.id = ?1",
            params![fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((st_id.as_str(), rel.as_str(), got_aid), ("archive", "a.jpg", aid));

    // Second recover is strictly idempotent (0 open entries, still ready).
    let rep2 = db2.recover_journal(&req).unwrap();
    assert!(rep2.entries.is_empty());
    assert!(rep2.readiness_after.ready);
}

#[test]
fn d10b_decision_matrix_holds_both_present_both_missing_diff_content_and_offline() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let d1 = b"SAME-SIZE-CASE-1";
    let d2 = b"SAME-SIZE-CASE-2";
    let d3 = b"SAME-SIZE-CASE-3";
    let d4 = b"SAME-SIZE-CASE-4";
    let diff = b"DIFF-SIZE-654321"; // exact same byte length (16 bytes) -> must hash, not trust size!

    // 1. Both src and dst present (Move) -> HELD (never delete original!)
    let (a1, _, f1, h1) = seed_file_record(&db, "hot", "both.jpg", d1);
    fs::write(src_root.join("both.jpg"), d1).unwrap();
    fs::write(dst_root.join("both.jpg"), d1).unwrap();
    let j1 = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Verified,
        Some(a1),
        Some(f1),
        Some(("hot", "both.jpg")),
        Some(("archive", "both.jpg")),
        &h1,
        d1.len() as i64,
    );

    // 2. Both missing (Move) -> HELD
    let (a2, _, f2, h2) = seed_file_record(&db, "hot", "none.jpg", d2);
    let j2 = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Verified,
        Some(a2),
        Some(f2),
        Some(("hot", "none.jpg")),
        Some(("archive", "none.jpg")),
        &h2,
        d2.len() as i64,
    );

    // 3. Same size, DIFFERENT content at dst (Backup) -> HELD (hash mismatch caught!)
    let (a3, _, f3, h3) = seed_file_record(&db, "hot", "diff.jpg", d3);
    fs::write(src_root.join("diff.jpg"), d3).unwrap();
    fs::write(dst_root.join("diff.jpg"), diff).unwrap();
    let j3 = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(a3),
        Some(f3),
        Some(("hot", "diff.jpg")),
        Some(("archive", "diff.jpg")),
        &h3,
        d3.len() as i64,
    );

    // 4. Src only, dst missing (Move planned) -> ROLLED BACK
    let (a4, _, f4, h4) = seed_file_record(&db, "hot", "src_only.jpg", d4);
    fs::write(src_root.join("src_only.jpg"), d4).unwrap();
    let j4 = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Planned,
        Some(a4),
        Some(f4),
        Some(("hot", "src_only.jpg")),
        Some(("archive", "src_only.jpg")),
        &h4,
        d4.len() as i64,
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();

    let action_of = |id: i64| rep.entries.iter().find(|e| e.journal_id == id).unwrap().action;
    assert_eq!(action_of(j1), RecoverAction::Held);
    assert_eq!(action_of(j2), RecoverAction::Held);
    assert_eq!(action_of(j3), RecoverAction::Held);
    assert_eq!(action_of(j4), RecoverAction::RolledBack);

    // Original and differing dst files are strictly untouched.
    assert!(src_root.join("both.jpg").exists());
    assert_eq!(fs::read(dst_root.join("diff.jpg")).unwrap(), diff);
    assert!(!rep.readiness_after.ready);
}

#[test]
fn d10b_offline_storage_and_mount_change_hold_without_marking_missing() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let data = b"OFFLINE-CHECK";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "off.jpg", data);
    fs::write(src_root.join("off.jpg"), data).unwrap();
    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "off.jpg")),
        Some(("archive", "off.jpg")),
        &hash,
        data.len() as i64,
    );

    // Swap volume marker on dst_root to simulate wrong volume / mount change!
    write_volume_id_marker(&dst_root, "VOL-WRONG").unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.identity_req = IdentityRequirement::RequireVerified;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);

    // files.presence MUST remain 'present' (offline/mismatch != missing).
    let presence: String = db
        .conn()
        .query_row("SELECT presence FROM files WHERE id = ?1", params![fid], |r| r.get(0))
        .unwrap();
    assert_eq!(presence, "present");
}

#[test]
fn d10b_consistency_and_reference_mismatch_are_held_never_hidden_and_failed_not_resumed() {
    let (_dir, db, src_root, _dst_root) = seed_env();
    let data = b"CONSISTENCY-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "c.jpg", data);
    fs::write(src_root.join("c.jpg"), data).unwrap();

    // 1. Open history entry with missing journal_pending (only_in_history)
    let j_missing_pend = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "c.jpg")),
        Some(("archive", "c.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute("DELETE FROM journal_pending WHERE id = ?1", params![j_missing_pend])
        .unwrap();

    // 2. Open history entry with mismatched journal_pending.asset_id
    let j_ref_mismatch = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "c.jpg")),
        Some(("archive", "c2.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "UPDATE journal_pending SET asset_id = NULL WHERE id = ?1",
            params![j_ref_mismatch],
        )
        .unwrap();

    // 3. Failed entry (must remain 'failed' and never be resumed)
    let j_failed = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Failed,
        Some(aid),
        Some(fid),
        Some(("hot", "c.jpg")),
        Some(("archive", "c3.jpg")),
        &hash,
        data.len() as i64,
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();

    assert!(rep.consistency.only_in_history.contains(&j_missing_pend));
    assert!(rep.reference_mismatches.iter().any(|m| m.journal_id == j_ref_mismatch && m.field == "asset_id"));
    assert_eq!(
        rep.entries.iter().find(|e| e.journal_id == j_missing_pend).unwrap().action,
        RecoverAction::Held
    );
    assert_eq!(
        rep.entries.iter().find(|e| e.journal_id == j_ref_mismatch).unwrap().action,
        RecoverAction::Held
    );
    assert!(!rep.readiness_after.ready);
    assert_eq!(rep.readiness_after.failed_journal_count, 1);

    // Neither inconsistent entry was forced terminal, and failed entry stayed failed.
    assert_eq!(db.get_journal_entry(j_missing_pend).unwrap().unwrap().state, "planned");
    assert_eq!(db.get_journal_entry(j_ref_mismatch).unwrap().unwrap().state, "planned");
    assert_eq!(db.get_journal_entry(j_failed).unwrap().unwrap().state, "failed");
}

#[test]
fn d10b_concurrent_finalization_between_plan_and_apply_is_skipped_cleanly() {
    let (dir, db, src_root, _dst_root) = seed_env();
    let data = b"CONCURRENT-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "race.jpg", data);
    fs::write(src_root.join("race.jpg"), data).unwrap();
    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "race.jpg")),
        Some(("archive", "race.jpg")),
        &hash,
        data.len() as i64,
    );

    let db_path = dir.path().join("catalog.db");
    let hook = |entry_id: i64| {
        let other = Database::open(&db_path).unwrap();
        other
            .update_journal_state(entry_id, JournalState::Failed, None, Some("concurrently finalized"))
            .unwrap();
    };
    let hooks = RecoverTestHooks {
        before_apply_entry: Some(&hook),
        force_missing_file_identity: false,
    };

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::SkippedAlreadyChanged);
    assert_eq!(rep.entries[0].resulting_state, "failed");
    assert_eq!(db.get_journal_entry(jid).unwrap().unwrap().state, "failed");
}

#[test]
fn d10b_artifacts_preserve_reused_tmp_swapped_volume_and_missing_identity() {
    let (_dir, db, _src_root, dst_root) = seed_env();

    // 1. Reused tmp name (create tmp, record identity, replace with new file of same name)
    let reused_path = dst_root.join(".reused.tmp");
    let orig_cand = {
        let mut f = fs::File::create(&reused_path).unwrap();
        f.write_all(b"orig").unwrap();
        OwnedTmpCandidate::from_open_file(Some(10), "archive", ".reused.tmp", &f)
    };
    fs::remove_file(&reused_path).unwrap();
    fs::write(&reused_path, b"UNRELATED-NEW-FILE").unwrap();

    // 2. Unverified candidate (missing identity)
    let unverified_path = dst_root.join(".unverified.tmp");
    fs::write(&unverified_path, b"KEEP-UNVERIFIED").unwrap();
    let unverified_cand = OwnedTmpCandidate::unverified(Some(11), "archive", ".unverified.tmp");

    // 3. Valid owned tmp candidate (identity verified, still preserved because atomic
    //    handle-pinned unlink is unavailable in safe Rust)
    let valid_path = dst_root.join(".wingpv-tmp-12-00000000-0000-7000-8000-000000000012");
    let valid_cand = {
        let mut f = fs::File::create(&valid_path).unwrap();
        f.write_all(b"owned-tmp").unwrap();
        OwnedTmpCandidate::from_open_file(
            Some(12),
            "archive",
            ".wingpv-tmp-12-00000000-0000-7000-8000-000000000012",
            &f,
        )
    };

    let candidates = [orig_cand, unverified_cand, valid_cand];
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.scan_tmp_files = false;
    req.identity_req = IdentityRequirement::RequireVerified;
    req.cleanup_candidates = &candidates;

    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.tmp_removed_count, 0);
    assert_eq!(fs::read(&valid_path).unwrap(), b"owned-tmp");
    assert_eq!(fs::read(&reused_path).unwrap(), b"UNRELATED-NEW-FILE");
    assert_eq!(fs::read(&unverified_path).unwrap(), b"KEEP-UNVERIFIED");
    assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(10)));
    assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(11)));
    assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(12)));

    // 4. Forced missing FileIdentity preserves file cleanly without panic
    let no_id_path = dst_root.join(".noid.tmp");
    let no_id_cand = {
        let mut f = fs::File::create(&no_id_path).unwrap();
        f.write_all(b"keep-noid").unwrap();
        OwnedTmpCandidate::from_open_file(Some(13), "archive", ".noid.tmp", &f)
    };
    let cands2 = [no_id_cand];
    req.cleanup_candidates = &cands2;
    let hooks = RecoverTestHooks {
        before_apply_entry: None,
        force_missing_file_identity: true,
    };
    let rep2 = db.recover_journal_with_hook(&req, &hooks).unwrap();
    assert_eq!(rep2.tmp_removed_count, 0);
    assert_eq!(fs::read(&no_id_path).unwrap(), b"keep-noid");
    assert!(rep2.retained_artifacts.iter().any(|a| a.journal_id == Some(13)));
}

#[test]
fn d10b_backup_verified_finalizes_and_superseded_resolves_without_resolving_diff_content_failed() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let data = b"BACKUP-CONTENT-A";
    let other_hash = blake3::hash(b"DIFFERENT-CONTENT-B").to_hex().to_string();
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "b.jpg", data);
    fs::write(src_root.join("b.jpg"), data).unwrap();
    fs::write(dst_root.join("b.jpg"), data).unwrap();

    // Prior failed backup at the SAME dst with DIFFERENT content hash -> MUST stay failed!
    let j_diff_failed = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Failed,
        Some(aid),
        Some(fid),
        Some(("hot", "b.jpg")),
        Some(("archive", "b.jpg")),
        &other_hash,
        data.len() as i64,
    );

    // Verified backup ready to finalize
    let j_ver = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "b.jpg")),
        Some(("archive", "b.jpg")),
        &hash,
        data.len() as i64,
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries.len(), 1);
    assert_eq!(rep.entries[0].journal_id, j_ver);
    assert_eq!(rep.entries[0].action, RecoverAction::FinalizedCommitted);
    // Recovered backup MUST be registered with role='backup' (not 'original').
    let dst_role: String = db
        .conn()
        .query_row(
            "SELECT f.role FROM files f JOIN storage_config sc ON sc.storage_key = f.storage_key WHERE sc.id = 'archive' AND f.rel_path = 'b.jpg'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dst_role, "backup");
    // Different-content failed entry at same destination MUST remain 'failed'.
    assert_eq!(db.get_journal_entry(j_diff_failed).unwrap().unwrap().state, "failed");

    // Now a second planned backup for the exact same already-present file -> ResolvedSuperseded
    let j_dup = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "b.jpg")),
        Some(("archive", "b.jpg")),
        &hash,
        data.len() as i64,
    );
    let rep2 = db.recover_journal(&req).unwrap();
    assert_eq!(rep2.entries.len(), 1);
    assert_eq!(rep2.entries[0].journal_id, j_dup);
    assert_eq!(rep2.entries[0].action, RecoverAction::ResolvedSuperseded);
    assert!(rep2.readiness_after.ready);
}

#[test]
fn d10b_retention_planned_rolls_back_and_verified_holds_for_review() {
    let (_dir, db, src_root, _dst_root) = seed_env();
    let data = b"RETENTION-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "r.jpg", data);
    fs::write(src_root.join("r.jpg"), data).unwrap();

    let j_planned = insert_open_journal(
        &db,
        JournalOpType::TrashPut,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "r.jpg")),
        Some(("hot", ".wing-photovault-trash/r.jpg")),
        &hash,
        data.len() as i64,
    );
    let j_verified = insert_open_journal(
        &db,
        JournalOpType::TrashDelete,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", ".wing-photovault-trash/old.jpg")),
        None,
        &hash,
        data.len() as i64,
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(
        rep.entries.iter().find(|e| e.journal_id == j_planned).unwrap().action,
        RecoverAction::RolledBack
    );
    assert_eq!(
        rep.entries.iter().find(|e| e.journal_id == j_verified).unwrap().action,
        RecoverAction::Held
    );
    assert!(!rep.readiness_after.ready);
}

#[test]
fn d10b_stray_pending_blocks_readiness_and_swapped_volume_preserves_tmp() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let data = b"STRAY-PENDING";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "s.jpg", data);
    fs::write(src_root.join("s.jpg"), data).unwrap();

    // Terminal history row with stray journal_pending row (only_in_pending)
    let j_term = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Committed,
        Some(aid),
        Some(fid),
        Some(("hot", "s.jpg")),
        Some(("archive", "s.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "INSERT INTO journal_pending (id, host_id, asset_id, file_id) VALUES (?1, 'h1', ?2, ?3)",
            params![j_term, aid, fid],
        )
        .unwrap();

    let readiness = db.check_journal_health().unwrap();
    assert!(!readiness.ready);
    assert!(readiness.consistency.only_in_pending.contains(&j_term));

    // Swapped volume marker prevents tmp cleanup
    let tmp_path = dst_root.join(".swap.tmp");
    let cand = {
        let mut f = fs::File::create(&tmp_path).unwrap();
        f.write_all(b"swap-tmp").unwrap();
        OwnedTmpCandidate::from_open_file(Some(99), "archive", ".swap.tmp", &f)
    };
    write_volume_id_marker(&dst_root, "VOL-SWAPPED").unwrap();

    let cands = [cand];
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.scan_tmp_files = false;
    req.identity_req = IdentityRequirement::RequireVerified;
    req.cleanup_candidates = &cands;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.tmp_removed_count, 0);
    assert_eq!(fs::read(&tmp_path).unwrap(), b"swap-tmp");
    assert!(rep.retained_artifacts.iter().any(|a| a.journal_id == Some(99)));
}

#[test]
fn review_p1_move_holds_when_source_catalog_row_changed_to_different_content() {
    let (_dir, db, _src_root, dst_root) = seed_env();
    let data_a = b"CONTENT-A-ORIGINAL";
    let data_b = b"CONTENT-B-RESCANNED";
    let (aid_a, _, fid_a, hash_a) = seed_file_record(&db, "hot", "x.jpg", data_a);
    let (aid_b, cid_b, _, _) = seed_file_record(&db, "hot", "other_b.jpg", data_b);

    // Destination holds old content A, source is gone, journal is verified for A.
    fs::write(dst_root.join("x.jpg"), data_a).unwrap();
    let jid = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Verified,
        Some(aid_a),
        Some(fid_a),
        Some(("hot", "x.jpg")),
        Some(("archive", "x.jpg")),
        &hash_a,
        data_a.len() as i64,
    );

    // Simulate rescan updating the same file_id `fid_a` to point to content B!
    db.conn()
        .execute(
            "UPDATE files SET content_id = ?1, asset_id = ?2 WHERE id = ?3",
            params![cid_b, aid_b, fid_a],
        )
        .unwrap();

    // dry-run MUST match actual run and report Held (not FinalizedCommitted).
    let mut dry_req = RecoverRequest::new("h1");
    dry_req.dry_run = true;
    let dry_rep = db.recover_journal(&dry_req).unwrap();
    assert_eq!(dry_rep.entries[0].action, RecoverAction::Held);

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
    assert!(!rep.readiness_after.ready);
    // file_id was NOT relocated to archive.
    let st: String = db
        .conn()
        .query_row(
            "SELECT sc.id FROM files f JOIN storage_config sc ON sc.storage_key = f.storage_key WHERE f.id = ?1",
            params![fid_a],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(st, "hot");
}

#[test]
fn review_p1_backup_holds_when_destination_is_reserved_by_retained() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let data = b"RETAINED-COLLISION";
    let (aid, cid, fid, hash) = seed_file_record(&db, "hot", "ret.jpg", data);
    fs::write(src_root.join("ret.jpg"), data).unwrap();
    fs::write(dst_root.join("ret.jpg"), data).unwrap();

    let dst_sk = db.resolve_storage_key("archive").unwrap().unwrap();
    db.conn()
        .execute(
            "INSERT INTO retention_history (event_id, kind, legacy_id, storage, original_path, original_role, held_path, hash_algo, hash_hex, bytes, reason, entered)
                 VALUES (1, 'trash', 1, 'archive', 'ret.jpg', 'backup', 'ret.jpg', 'blake3', ?1, ?2, 'test', 1000)",
            params![hash, data.len() as i64],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO retained (event_id, storage_key, held_path, asset_id, content_id, restore_role, observation)
                 VALUES (1, ?1, 'ret.jpg', ?2, ?3, 'backup', 'present')",
            params![dst_sk, aid, cid],
        )
        .unwrap();

    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "ret.jpg")),
        Some(("archive", "ret.jpg")),
        &hash,
        data.len() as i64,
    );

    // dry-run MUST match actual run and report Held (not FinalizedCommitted).
    let mut dry_req = RecoverRequest::new("h1");
    dry_req.dry_run = true;
    let dry_rep = db.recover_journal(&dry_req).unwrap();
    assert_eq!(dry_rep.entries[0].action, RecoverAction::Held);

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
    // Must NOT be double-registered in `files`!
    let file_cnt: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'ret.jpg'",
            params![dst_sk],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(file_cnt, 0);

    // Also test hardlink alias to a retained file (different rel_path, same physical file)!
    let alias_path = dst_root.join("ret_hardlink_alias.jpg");
    fs::hard_link(dst_root.join("ret.jpg"), &alias_path).unwrap();
    let j_alias = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "ret.jpg")),
        Some(("archive", "ret_hardlink_alias.jpg")),
        &hash,
        data.len() as i64,
    );
    let dry_alias = db.recover_journal(&dry_req).unwrap();
    assert_eq!(
        dry_alias
            .entries
            .iter()
            .find(|e| e.journal_id == j_alias)
            .unwrap()
            .action,
        RecoverAction::Held
    );
    let rep_alias = db.recover_journal(&req).unwrap();
    assert_eq!(
        rep_alias
            .entries
            .iter()
            .find(|e| e.journal_id == j_alias)
            .unwrap()
            .action,
        RecoverAction::Held
    );
    let alias_cnt: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'ret_hardlink_alias.jpg'",
            params![dst_sk],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(alias_cnt, 0);
}

#[test]
fn review_p2_concurrent_pending_reference_mutation_between_plan_and_apply_is_held() {
    let (dir, db, src_root, _dst_root) = seed_env();
    let data = b"PENDING-REF-RACE";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "p.jpg", data);
    fs::write(src_root.join("p.jpg"), data).unwrap();
    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "p.jpg")),
        Some(("archive", "p.jpg")),
        &hash,
        data.len() as i64,
    );

    let db_path = dir.path().join("catalog.db");
    let hook = |entry_id: i64| {
        let other = Database::open(&db_path).unwrap();
        other
            .conn()
            .execute(
                "UPDATE journal_pending SET asset_id = NULL WHERE id = ?1",
                params![entry_id],
            )
            .unwrap();
    };
    let hooks = RecoverTestHooks {
        before_apply_entry: Some(&hook),
        force_missing_file_identity: false,
    };

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
    assert_eq!(db.get_journal_entry(jid).unwrap().unwrap().state, "planned");
    assert_eq!(db.count_pending_journal().unwrap(), 1);
    assert!(!rep.readiness_after.ready);
}

#[test]
fn review3_p1_self_backup_hardlink_is_held_in_dry_run_and_apply() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let data = b"SELF-BACKUP-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "sb.jpg", data);
    let sp = src_root.join("sb.jpg");
    let dp = dst_root.join("sb.jpg");
    fs::write(&sp, data).unwrap();
    // Replace dst with a hardlink to src (same physical file, no independent backup copy!)
    fs::hard_link(&sp, &dp).unwrap();

    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "sb.jpg")),
        Some(("archive", "sb.jpg")),
        &hash,
        data.len() as i64,
    );

    let mut dry_req = RecoverRequest::new("h1");
    dry_req.dry_run = true;
    assert_eq!(
        db.recover_journal(&dry_req).unwrap().entries[0].action,
        RecoverAction::Held
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
    assert!(!rep.readiness_after.ready);
}

#[test]
fn review3_p1_dst_disappearing_before_commit_is_held_for_move_and_backup() {
    let (_dir, db, _src_root, dst_root) = seed_env();
    let data = b"DISAPPEAR-MOVE";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "gone.jpg", data);
    let dp = dst_root.join("gone.jpg");
    fs::write(&dp, data).unwrap();
    let jid = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "gone.jpg")),
        Some(("archive", "gone.jpg")),
        &hash,
        data.len() as i64,
    );

    let dp_clone = dp.clone();
    let hook = move |_: i64| {
        let _ = fs::remove_file(&dp_clone);
    };
    let hooks = RecoverTestHooks {
        before_apply_entry: Some(&hook),
        force_missing_file_identity: false,
    };
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
    assert!(!rep.readiness_after.ready);
}

#[test]
fn review3_p1_rollback_and_resolve_superseded_reverify_grounds_in_tx() {
    let (dir, db, src_root, dst_root) = seed_env();
    let data = b"REVERIFY-ROLLBACK";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "rb.jpg", data);
    fs::write(src_root.join("rb.jpg"), data).unwrap();

    // 1. Copied backup with missing dst -> dst appears before RollBack apply -> MUST Hold!
    let j_rb = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Copied,
        Some(aid),
        Some(fid),
        Some(("hot", "rb.jpg")),
        Some(("archive", "rb.jpg")),
        &hash,
        data.len() as i64,
    );
    let dst_rb = dst_root.join("rb.jpg");
    let hook_rb = move |id: i64| {
        if id == j_rb {
            fs::write(&dst_rb, data).unwrap();
        }
    };
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep_rb = db
        .recover_journal_with_hook(
            &req,
            &RecoverTestHooks {
                before_apply_entry: Some(&hook_rb),
                force_missing_file_identity: false,
            },
        )
        .unwrap();
    assert_eq!(rep_rb.entries[0].action, RecoverAction::Held);
    assert_eq!(db.get_journal_entry(j_rb).unwrap().unwrap().state, "copied");

    // Clear j_rb, then test ResolveSuperseded where catalog row turns `missing` before apply.
    db.update_journal_state(j_rb, JournalState::Failed, None, Some("reset"))
        .unwrap();
    let (_, _, dst_fid, _) = {
        let dst_sk = db.resolve_storage_key("archive").unwrap().unwrap();
        let cid: i64 = db
            .conn()
            .query_row("SELECT content_id FROM files WHERE id = ?1", params![fid], |r| r.get(0))
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO files (storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, content_id, asset_id, role, presence, created_at, updated_at)
                     VALUES (?1, 'rb.jpg', 'rb.jpg', 'rb', 'jpg', ?2, 1000, ?3, ?4, 'backup', 'present', 1000, 1000)",
                params![dst_sk, data.len() as i64, cid, aid],
            )
            .unwrap();
        (aid, cid, db.conn().last_insert_rowid(), hash.clone())
    };
    let j_sup = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "rb.jpg")),
        Some(("archive", "rb.jpg")),
        &hash,
        data.len() as i64,
    );
    let db_path = dir.path().join("catalog.db");
    let hook_sup = move |id: i64| {
        if id == j_sup {
            let other = Database::open(&db_path).unwrap();
            other
                .conn()
                .execute(
                    "UPDATE files SET presence = 'missing' WHERE id = ?1",
                    params![dst_fid],
                )
                .unwrap();
        }
    };
    let rep_sup = db
        .recover_journal_with_hook(
            &req,
            &RecoverTestHooks {
                before_apply_entry: Some(&hook_sup),
                force_missing_file_identity: false,
            },
        )
        .unwrap();
    assert_eq!(rep_sup.entries[0].action, RecoverAction::Held);
    assert_eq!(db.get_journal_entry(j_sup).unwrap().unwrap().state, "planned");
}

#[test]
fn review3_p1_move_rollback_holds_when_source_catalog_row_changed() {
    let (_dir, db, src_root, _dst_root) = seed_env();
    let data_a = b"MOVE-RB-A";
    let data_b = b"MOVE-RB-B";
    let (aid_a, _, fid_a, hash_a) = seed_file_record(&db, "hot", "mrb.jpg", data_a);
    let (aid_b, cid_b, _, _) = seed_file_record(&db, "hot", "mrb_b.jpg", data_b);
    fs::write(src_root.join("mrb.jpg"), data_a).unwrap();

    let jid = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Planned,
        Some(aid_a),
        Some(fid_a),
        Some(("hot", "mrb.jpg")),
        Some(("archive", "mrb.jpg")),
        &hash_a,
        data_a.len() as i64,
    );
    // Update catalog row for fid_a to B while disk still has A -> rollback must Hold!
    db.conn()
        .execute(
            "UPDATE files SET content_id = ?1, asset_id = ?2 WHERE id = ?3",
            params![cid_b, aid_b, fid_a],
        )
        .unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
}

#[test]
fn review3_p1_ingest_holds_when_external_source_missing_or_different_host() {
    let (dir, db, _src_root, _dst_root) = seed_env();
    db.upsert_host("h2", "OtherPC", "windows").unwrap();
    let data = b"INGEST-EXT-DATA";
    let hash = blake3::hash(data).to_hex().to_string();
    let ext_path = dir.path().join("external_card.jpg");

    // 1. Both external source and dst missing on same host -> MUST Hold!
    let j_missing = insert_open_journal(
        &db,
        JournalOpType::Import,
        JournalState::Verified,
        None,
        None,
        None,
        Some(("hot", "ing1.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "UPDATE journal_history SET src_rel_path = ?1 WHERE id = ?2",
            params![ext_path.to_str().unwrap(), j_missing],
        )
        .unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, j_missing);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);

    // 2. Different host ('h2') owning external source -> MUST Hold (even if file exists locally)!
    fs::write(&ext_path, data).unwrap();
    let j_other_host = db
        .insert_journal_entry(&crate::model::JournalEntryInput {
            op_group_id: "grp-ing".to_string(),
            op_type: JournalOpType::Import,
            state: JournalState::Planned,
            host_id: Some("h2".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: Some(ext_path.to_str().unwrap().to_string()),
            dst_storage_id: Some("hot".to_string()),
            dst_rel_path: Some("ing2.jpg".to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(hash.clone()),
            actual_hash: None,
            byte_size: Some(data.len() as i64),
            error_message: None,
        })
        .unwrap();
    let rep2 = db.recover_journal(&req).unwrap();
    assert_eq!(
        rep2.entries
            .iter()
            .find(|e| e.journal_id == j_other_host)
            .unwrap()
            .action,
        RecoverAction::Held
    );

    // 3. Same host ('h1') with intact external source and missing dst -> RolledBack!
    // (j_missing now sees ext_path matching data)
    assert_eq!(
        rep2.entries
            .iter()
            .find(|e| e.journal_id == j_missing)
            .unwrap()
            .action,
        RecoverAction::RolledBack
    );
}

#[test]
fn review3_p2_scan_tmp_files_detects_catalog_tmp_naming_and_protects_catalog_original() {
    let (_dir, db, src_root, dst_root) = seed_env();
    let data = b"ORIGINAL-FILE";
    let _ = seed_file_record(&db, "hot", "original.jpg", data);
    let orig_path = src_root.join("original.jpg");
    fs::write(&orig_path, data).unwrap();

    // Create an actual tmp file `.wingpv-tmp-42-<uuid>` under archive/sub
    let sub = dst_root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let catalog_tmp = sub.join(".wingpv-tmp-42-0193f1a2-b3c4-7000-8000-123456789abc");
    fs::write(&catalog_tmp, b"partial-catalog-tmp").unwrap();

    // Even if an internal candidate points to `hot/original.jpg`, it MUST NOT be deleted!
    let cand = {
        let f = fs::File::open(&orig_path).unwrap();
        OwnedTmpCandidate::from_open_file(None, "hot", "original.jpg", &f)
    };
    let cands = [cand];
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.scan_tmp_files = true;
    req.cleanup_candidates = &cands;

    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.tmp_removed_count, 0);
    assert_eq!(fs::read(&orig_path).unwrap(), data);
    assert_eq!(fs::read(&catalog_tmp).unwrap(), b"partial-catalog-tmp");
    assert!(rep
        .retained_artifacts
        .iter()
        .any(|a| a.journal_id == Some(42) && a.path.contains(".wingpv-tmp-42-")));
}

#[allow(clippy::too_many_arguments)]
fn insert_open_journal_with_msg(
    db: &Database,
    op_type: JournalOpType,
    state: JournalState,
    aid: Option<i64>,
    fid: Option<i64>,
    src: Option<(&str, &str)>,
    dst: Option<(&str, &str)>,
    hash: &str,
    size: i64,
    error_message: Option<String>,
) -> i64 {
    let input = crate::model::JournalEntryInput {
        op_group_id: "grp-test".to_string(),
        op_type,
        state,
        host_id: Some("h1".to_string()),
        asset_id: aid,
        file_id: fid,
        src_storage_id: src.map(|(s, _)| s.to_string()),
        src_rel_path: src.map(|(_, p)| p.to_string()),
        dst_storage_id: dst.map(|(s, _)| s.to_string()),
        dst_rel_path: dst.map(|(_, p)| p.to_string()),
        expected_algo: Some("blake3".to_string()),
        expected_hash: Some(hash.to_string()),
        actual_hash: (state == JournalState::Verified).then(|| hash.to_string()),
        byte_size: Some(size),
        error_message,
    };
    db.insert_journal_entry(&input).unwrap()
}

fn seed_retained_via_d9(
    db: &Database,
    file_id: i64,
    kind: RetentionKind,
    held_rel_path: &str,
) -> i64 {
    let out = db
        .put_to_retention(&crate::repo::PutToRetentionRequest {
            op_group_id: "grp-d9-seed",
            host_id: "h1",
            file_id,
            kind,
            held_rel_path,
            reason: "seed test",
            expires_ns: (kind == RetentionKind::Trash).then_some(2_000_000_000_000_000_000),
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    out.event_id.expect("put_to_retention must return event_id")
}

#[test]
fn review3_p2_d7_d8_d9_reopen_matrix_and_two_connection_recovery() {
    let (dir, db, src_root, dst_root) = seed_env();
    let d_q = b"QUAR-DATA";
    let d_qt = b"Q2T-DATA";
    let d_r = b"REST-DATA";
    let d_tr = b"TREST-DATA";
    let (aq, _, fq, hq) = seed_file_record(&db, "hot", "q.jpg", d_q);
    let (aqt, _, fqt, hqt) = seed_file_record(&db, "hot", "qt.jpg", d_qt);
    let (ar, _, fr, hr) = seed_file_record(&db, "hot", "r.jpg", d_r);
    let (atr, _, ftr, htr) = seed_file_record(&db, "hot", "tr.jpg", d_tr);

    fs::write(src_root.join("q.jpg"), d_q).unwrap();
    fs::write(src_root.join("qt.jpg"), d_qt).unwrap();
    fs::write(src_root.join("r.jpg"), d_r).unwrap();
    fs::write(src_root.join("tr.jpg"), d_tr).unwrap();

    // Create genuine active retained states via D9 `put_to_retention` for retention-source ops.
    let ev_qt = seed_retained_via_d9(&db, fqt, RetentionKind::Quarantine, ".q/qt.jpg");
    let ev_r = seed_retained_via_d9(&db, fr, RetentionKind::Quarantine, ".q/r.jpg");
    let ev_tr = seed_retained_via_d9(&db, ftr, RetentionKind::Trash, ".t/tr.jpg");

    let jq = insert_open_journal(
        &db,
        JournalOpType::Quarantine,
        JournalState::Copied,
        Some(aq),
        Some(fq),
        Some(("hot", "q.jpg")),
        Some(("hot", ".q/q.jpg")),
        &hq,
        d_q.len() as i64,
    );
    let jqt = insert_open_journal_with_msg(
        &db,
        JournalOpType::QuarantineToTrash,
        JournalState::Planned,
        Some(aqt),
        None,
        Some(("hot", ".q/qt.jpg")),
        Some(("hot", ".t/qt.jpg")),
        &hqt,
        d_qt.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({
                "op": "quarantine_to_trash",
                "source_event_id": ev_qt,
                "reason": "move",
                "expires_ns": 2_000_000_000_000_000_000i64,
                "restore_role": "original",
            })
        )),
    );
    let jr = insert_open_journal_with_msg(
        &db,
        JournalOpType::Restore,
        JournalState::Planned,
        Some(ar),
        None,
        Some(("hot", ".q/r.jpg")),
        Some(("hot", "restored/r.jpg")),
        &hr,
        d_r.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({
                "op": "restore",
                "event_id": ev_r,
                "dst_storage_id": "hot",
                "dst_rel_path": "restored/r.jpg",
                "restore_role": "original",
            })
        )),
    );
    let jtr = insert_open_journal_with_msg(
        &db,
        JournalOpType::TrashRestore,
        JournalState::Verified,
        Some(atr),
        None,
        Some(("hot", ".t/tr.jpg")),
        Some(("hot", "restored/tr.jpg")),
        &htr,
        d_tr.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({
                "op": "trash_restore",
                "event_id": ev_tr,
                "dst_storage_id": "hot",
                "dst_rel_path": "restored/tr.jpg",
                "restore_role": "original",
            })
        )),
    );
    // Close DB (simulate crash without cleanup) and reopen via 2 separate connections.
    drop(db);

    let db_path = dir.path().join("catalog.db");
    let conn1 = Database::open(&db_path).unwrap();
    let conn2 = Database::open(&db_path).unwrap();

    // Recover with limit=2 first (partial recovery), then finish with conn2.
    let mut req_part = RecoverRequest::new("h1");
    req_part.dry_run = false;
    req_part.limit = Some(2);
    let rep1 = conn1.recover_journal(&req_part).unwrap();
    assert_eq!(rep1.entries.len(), 2);

    let mut req_all = RecoverRequest::new("h1");
    req_all.dry_run = false;
    let rep2 = conn2.recover_journal(&req_all).unwrap();
    let _ = rep2;

    // Verify expected states: jq/jqt/jr rolled back, jtr (verified) held for D9 review.
    assert_eq!(conn1.get_journal_entry(jq).unwrap().unwrap().state, "rolled_back");
    assert_eq!(conn1.get_journal_entry(jqt).unwrap().unwrap().state, "rolled_back");
    assert_eq!(conn1.get_journal_entry(jr).unwrap().unwrap().state, "rolled_back");
    assert_eq!(conn1.get_journal_entry(jtr).unwrap().unwrap().state, "verified");
    assert!(!conn1.check_journal_health().unwrap().ready);
    let _ = dst_root;
}

#[test]
fn review3_p1_parent_junction_outside_root_is_held_even_when_file_missing() {
    let (dir, db, src_root, dst_root) = seed_env();
    let data = b"JUNCTION-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "sub/x.jpg", data);
    fs::create_dir_all(dst_root.join("sub")).unwrap();
    fs::write(dst_root.join("sub/x.jpg"), data).unwrap();

    let outside = dir.path().join("outside_empty");
    fs::create_dir_all(&outside).unwrap();
    let sub_link = src_root.join("sub");
    #[cfg(windows)]
    let linked = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            sub_link.to_str().unwrap(),
            outside.to_str().unwrap(),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &sub_link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let linked = false;

    if !linked {
        return;
    }

    let jid = insert_open_journal(
        &db,
        JournalOpType::Move,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "sub/x.jpg")),
        Some(("archive", "sub/x.jpg")),
        &hash,
        data.len() as i64,
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::Held);
    assert!(!rep.readiness_after.ready);
}

fn assert_d9_held(db: &Database, jid: i64) {
    let journal = || {
        db.conn()
            .query_row(
                "SELECT h.*, p.* FROM journal_history h JOIN journal_pending p USING(id)
                     WHERE h.id = ?1",
                [jid],
                |row| {
                    (0..row.as_ref().column_count())
                        .map(|i| row.get(i))
                        .collect::<rusqlite::Result<Vec<rusqlite::types::Value>>>()
                },
            )
            .unwrap()
    };
    let before = journal();
    for dry_run in [true, false] {
        let mut req = RecoverRequest::new("h1");
        req.dry_run = dry_run;
        let rep = db.recover_journal(&req).unwrap();
        assert_eq!(rep.entries.len(), 1);
        assert_eq!(rep.entries[0].journal_id, jid);
        assert_eq!(
            rep.entries[0].action,
            RecoverAction::Held,
            "{:?}",
            rep.entries[0]
        );
        assert!(!rep.readiness_after.ready);
        assert_eq!(journal(), before);
    }
}

fn assert_d9_rollback(db: &Database, jid: i64) {
    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::RolledBack);
    assert!(rep.readiness_after.ready);
}

#[test]
fn issue95_d9_history_path_mismatch_holds() {
    for (op, kind, dst) in [
        (JournalOpType::TrashDelete, RetentionKind::Trash, ".t/a.jpg"),
        (
            JournalOpType::TrashRestore,
            RetentionKind::Trash,
            "restored.jpg",
        ),
        (
            JournalOpType::Restore,
            RetentionKind::Quarantine,
            "restored.jpg",
        ),
        (
            JournalOpType::QuarantineToTrash,
            RetentionKind::Quarantine,
            ".trash/a.jpg",
        ),
    ] {
        let (_dir, db, root, _) = seed_env();
        let (aid, _, fid, hash) = seed_file_record(&db, "hot", "a.jpg", b"AAAA");
        fs::write(root.join("a.jpg"), b"AAAA").unwrap();
        let held = ".t/a.jpg";
        let event = seed_retained_via_d9(&db, fid, kind, held);
        let key = if op == JournalOpType::QuarantineToTrash {
            "source_event_id"
        } else {
            "event_id"
        };
        let meta = serde_json::json!({"op": op.as_str(), (key): event});
        let jid = insert_open_journal_with_msg(
            &db,
            op,
            JournalState::Planned,
            Some(aid),
            None,
            Some(("hot", held)),
            Some(("hot", dst)),
            &hash,
            4,
            Some(format!("d9_recovery={meta}")),
        );
        let set_path = |path: &str| {
            assert_eq!(
                db.conn()
                    .execute(
                        "UPDATE retention_history SET held_path=?1 WHERE event_id=?2",
                        params![path, event],
                    )
                    .unwrap(),
                1
            );
        };
        set_path(".t/other.jpg");
        let history = db.get_retention_history(event).unwrap().unwrap();
        let active = db.get_active_retention(event).unwrap().unwrap();
        assert_d9_held(&db, jid);
        assert_eq!(db.get_retention_history(event).unwrap().unwrap(), history);
        assert_eq!(db.get_active_retention(event).unwrap().unwrap(), active);
        assert_eq!(fs::read(root.join(held)).unwrap(), b"AAAA");
        assert!(!root.join(".t/other.jpg").exists());
        if dst != held {
            assert!(!root.join(dst).exists());
        }
        set_path(held);
        assert_d9_rollback(&db, jid);
    }
}

#[test]
fn issue95_d9_source_catalog_mismatch_holds() {
    for op in [JournalOpType::TrashPut, JournalOpType::Quarantine] {
        let (_dir, db, root, _) = seed_env();
        let (aid, cid, fid, hash) = seed_file_record(&db, "hot", "a.jpg", b"AAAA");
        let (other_aid, other_cid, _, _) = seed_file_record(&db, "hot", "b.jpg", b"BBBB");
        fs::write(root.join("a.jpg"), b"AAAA").unwrap();
        let jid = insert_open_journal(
            &db,
            op,
            JournalState::Planned,
            Some(aid),
            Some(fid),
            Some(("hot", "a.jpg")),
            Some(("hot", ".t/a.jpg")),
            &hash,
            4,
        );
        let set_source = |content: i64, asset: i64| {
            assert_eq!(
                db.conn()
                    .execute(
                        "UPDATE files SET content_id=?1, asset_id=?2 WHERE id=?3",
                        params![content, asset, fid],
                    )
                    .unwrap(),
                1
            );
        };
        set_source(other_cid, other_aid);
        assert_d9_held(&db, jid);
        assert_eq!(fs::read(root.join("a.jpg")).unwrap(), b"AAAA");
        assert!(!root.join(".t/a.jpg").exists());
        set_source(cid, aid);
        assert_d9_rollback(&db, jid);
    }
}

#[test]
fn review4_p1_d9_source_retained_verification_distinguishes_valid_and_missing() {
    let (_dir, db, src_root, _dst_root) = seed_env();

    // Valid trash_delete and trash_restore backed by real active retained rows.
    let d_td = b"TD-VALID";
    let (atd, _, ftd, htd) = seed_file_record(&db, "hot", "td.jpg", d_td);
    fs::write(src_root.join("td.jpg"), d_td).unwrap();
    let ev_td = seed_retained_via_d9(&db, ftd, RetentionKind::Trash, ".t/td.jpg");

    let d_tr = b"TR-VALID";
    let (atr, _, ftr, htr) = seed_file_record(&db, "hot", "tr.jpg", d_tr);
    fs::write(src_root.join("tr.jpg"), d_tr).unwrap();
    let ev_tr = seed_retained_via_d9(&db, ftr, RetentionKind::Trash, ".t/tr.jpg");

    // Orphaned file on disk matching hash, but NO active retained row for event_id=42.
    let d_orphan = b"ORPHAN-RET";
    let h_orphan = blake3::hash(d_orphan).to_hex().to_string();
    fs::create_dir_all(src_root.join(".q")).unwrap();
    fs::write(src_root.join(".q/orphan.jpg"), d_orphan).unwrap();

    let j_td_ok = insert_open_journal_with_msg(
        &db,
        JournalOpType::TrashDelete,
        JournalState::Planned,
        Some(atd),
        None,
        Some(("hot", ".t/td.jpg")),
        Some(("hot", ".t/td.jpg")),
        &htd,
        d_td.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({ "op": "trash_delete", "event_id": ev_td })
        )),
    );
    let j_tr_ok = insert_open_journal_with_msg(
        &db,
        JournalOpType::TrashRestore,
        JournalState::Copied,
        Some(atr),
        None,
        Some(("hot", ".t/tr.jpg")),
        Some(("hot", "restored/tr.jpg")),
        &htr,
        d_tr.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({
                "op": "trash_restore",
                "event_id": ev_tr,
                "dst_storage_id": "hot",
                "dst_rel_path": "restored/tr.jpg",
            })
        )),
    );
    // Exact repro: restore/planned, file_id=NULL, event_id=42, no retained row -> Held.
    let j_missing_ret = insert_open_journal_with_msg(
        &db,
        JournalOpType::Restore,
        JournalState::Planned,
        None,
        None,
        Some(("hot", ".q/orphan.jpg")),
        Some(("hot", "restored/orphan.jpg")),
        &h_orphan,
        d_orphan.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({
                "op": "restore",
                "event_id": 42,
                "dst_storage_id": "hot",
                "dst_rel_path": "restored/orphan.jpg",
            })
        )),
    );
    // Wrong kind: Restore expects Quarantine, but ev_tr is Trash -> Held.
    let j_wrong_kind = insert_open_journal_with_msg(
        &db,
        JournalOpType::Restore,
        JournalState::Planned,
        Some(atr),
        None,
        Some(("hot", ".t/tr.jpg")),
        Some(("hot", "restored/wrong_kind.jpg")),
        &htr,
        d_tr.len() as i64,
        Some(format!(
            "d9_recovery={}",
            serde_json::json!({
                "op": "restore",
                "event_id": ev_tr,
                "dst_storage_id": "hot",
                "dst_rel_path": "restored/wrong_kind.jpg",
            })
        )),
    );
    // Missing d9_recovery metadata on trash_delete -> Held.
    let j_no_meta = insert_open_journal_with_msg(
        &db,
        JournalOpType::TrashDelete,
        JournalState::Planned,
        Some(atd),
        None,
        Some(("hot", ".t/td.jpg")),
        Some(("hot", ".t/td.jpg")),
        &htd,
        d_td.len() as i64,
        None,
    );

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    let action_of = |id: i64| {
        rep.entries
            .iter()
            .find(|e| e.journal_id == id)
            .unwrap()
            .action
    };
    assert_eq!(action_of(j_td_ok), RecoverAction::RolledBack);
    assert_eq!(action_of(j_tr_ok), RecoverAction::RolledBack);
    assert_eq!(action_of(j_missing_ret), RecoverAction::Held);
    assert_eq!(action_of(j_wrong_kind), RecoverAction::Held);
    assert_eq!(action_of(j_no_meta), RecoverAction::Held);
    assert!(!rep.readiness_after.ready);
}

#[test]
fn review4_p2_tx_reverify_detects_modified_journal_row_fields() {
    let (dir, db, src_root, dst_root) = seed_env();
    let data = b"ROW-MUTATION-RACE";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "x.jpg", data);
    fs::write(src_root.join("x.jpg"), data).unwrap();
    fs::write(dst_root.join("x.jpg"), data).unwrap();

    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "x.jpg")),
        Some(("archive", "x.jpg")),
        &hash,
        data.len() as i64,
    );

    let db_path = dir.path().join("catalog.db");
    let hook = |entry_id: i64| {
        let other = Database::open(&db_path).unwrap();
        other
            .conn()
            .execute(
                "UPDATE journal_history SET dst_rel_path = 'different.jpg' WHERE id = ?1",
                params![entry_id],
            )
            .unwrap();
    };
    let hooks = RecoverTestHooks {
        before_apply_entry: Some(&hook),
        force_missing_file_identity: false,
    };

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal_with_hook(&req, &hooks).unwrap();
    assert_eq!(rep.entries[0].journal_id, jid);
    assert_eq!(rep.entries[0].action, RecoverAction::SkippedAlreadyChanged);
    assert_eq!(db.get_journal_entry(jid).unwrap().unwrap().state, "verified");
    assert!(!rep.readiness_after.ready);

    let dst_sk = db.resolve_storage_key("archive").unwrap().unwrap();
    let cnt: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1",
            params![dst_sk],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cnt, 0);
}

#[test]
fn review4_p2_ingest_saves_absolute_path_and_recover_holds_relative_path() {
    let (_dir, db, _src_root, _dst_root) = seed_env();
    let rel = Path::new("Cargo.toml");
    assert!(rel.exists(), "expected Cargo.toml in crate working directory");
    let bytes = fs::read(rel).unwrap();
    let hash = blake3::hash(&bytes).to_hex().to_string();

    // 1. New ingest must persist an absolute `src_rel_path` even when given a relative path.
    let scan_run_id = db.start_scan_run("hot", "ingest").unwrap();
    let out = db
        .ingest_file_to_storage(&crate::repo::IngestFileRequest {
            op_group_id: "grp-ing-rel",
            host_id: "h1",
            dst_storage_id: "hot",
            expected_dst_root: None,
            dst_rel_path: "ingested/cargo.toml",
            src_path: rel,
            scan_run_id,
            media_kind: wing_photovault_core::model::MediaKind::Other,
            format: "toml",
            metadata: None,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    let j_ing = out.journal_id.expect("ingest must record journal_id");
    let stored = db
        .get_journal_entry(j_ing)
        .unwrap()
        .unwrap()
        .src_rel_path
        .unwrap();
    assert!(
        Path::new(&stored).is_absolute(),
        "expected absolute src_rel_path, got '{stored}'"
    );

    // 2. Existing open ingest entry with a relative `src_rel_path` MUST be Held even if
    //    the current working directory happens to contain a file with the same hash.
    let j_rel = db
        .insert_journal_entry(&crate::model::JournalEntryInput {
            op_group_id: "grp-ing-old-rel".to_string(),
            op_type: JournalOpType::Import,
            state: JournalState::Planned,
            host_id: Some("h1".to_string()),
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: Some("Cargo.toml".to_string()),
            dst_storage_id: Some("hot".to_string()),
            dst_rel_path: Some("ingested/missing.toml".to_string()),
            expected_algo: Some("blake3".to_string()),
            expected_hash: Some(hash),
            actual_hash: None,
            byte_size: Some(bytes.len() as i64),
            error_message: None,
        })
        .unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    let entry = rep.entries.iter().find(|e| e.journal_id == j_rel).unwrap();
    assert_eq!(entry.action, RecoverAction::Held);
    assert!(!rep.readiness_after.ready);
}

#[test]
fn review4_p2_two_connections_racing_same_journal_id_commits_once() {
    let (dir, db, src_root, dst_root) = seed_env();
    let data = b"SAME-ID-RACE";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "race.jpg", data);
    fs::write(src_root.join("race.jpg"), data).unwrap();
    fs::write(dst_root.join("race.jpg"), data).unwrap();

    let jid = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Verified,
        Some(aid),
        Some(fid),
        Some(("hot", "race.jpg")),
        Some(("archive", "race.jpg")),
        &hash,
        data.len() as i64,
    );
    drop(db);

    let db_path = dir.path().join("catalog.db");
    let conn1 = Database::open(&db_path).unwrap();
    let conn2_action = std::cell::RefCell::new(None);
    let hook = |entry_id: i64| {
        if entry_id == jid {
            let conn2 = Database::open(&db_path).unwrap();
            let mut req2 = RecoverRequest::new("h1");
            req2.dry_run = false;
            let rep2 = conn2.recover_journal(&req2).unwrap();
            let act = rep2
                .entries
                .iter()
                .find(|e| e.journal_id == jid)
                .unwrap()
                .action;
            *conn2_action.borrow_mut() = Some(act);
        }
    };
    let hooks = RecoverTestHooks {
        before_apply_entry: Some(&hook),
        force_missing_file_identity: false,
    };

    let mut req1 = RecoverRequest::new("h1");
    req1.dry_run = false;
    let rep1 = conn1.recover_journal_with_hook(&req1, &hooks).unwrap();
    assert_eq!(*conn2_action.borrow(), Some(RecoverAction::FinalizedCommitted));
    assert_eq!(rep1.entries[0].journal_id, jid);
    assert_eq!(rep1.entries[0].action, RecoverAction::SkippedAlreadyChanged);
    assert_eq!(conn1.get_journal_entry(jid).unwrap().unwrap().state, "committed");

    let dst_sk = conn1.resolve_storage_key("archive").unwrap().unwrap();
    let file_cnt: i64 = conn1
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'race.jpg'",
            params![dst_sk],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(file_cnt, 1);
    let pending_cnt: i64 = conn1
        .conn()
        .query_row("SELECT COUNT(*) FROM journal_pending", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pending_cnt, 0);
    assert!(conn1.check_journal_health().unwrap().ready);
}

#[test]
fn legacy_ingest_op_type_row_recovers_identically_to_import() {
    let (dir, db, _src_root, _dst_root) = seed_env();
    let data = b"LEGACY-INGEST-DATA";
    let hash = blake3::hash(data).to_hex().to_string();
    let ext_path = dir.path().join("legacy_card.jpg");
    fs::write(&ext_path, data).unwrap();

    // Insert one row as `'import'` and one rewritten to legacy `'ingest'` to simulate
    // an open journal row created by an older release; both must recover identically.
    let j_import = insert_open_journal(
        &db,
        JournalOpType::Import,
        JournalState::Planned,
        None,
        None,
        None,
        Some(("hot", "new_import.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "UPDATE journal_history SET src_rel_path = ?1 WHERE id = ?2",
            params![ext_path.to_str().unwrap(), j_import],
        )
        .unwrap();

    let j_legacy = insert_open_journal(
        &db,
        JournalOpType::Import,
        JournalState::Planned,
        None,
        None,
        None,
        Some(("hot", "legacy_ing.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "UPDATE journal_history SET op_type = 'ingest', src_rel_path = ?1 WHERE id = ?2",
            params![ext_path.to_str().unwrap(), j_legacy],
        )
        .unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    let rep = db.recover_journal(&req).unwrap();
    assert_eq!(rep.entries.len(), 2);
    let e_import = rep
        .entries
        .iter()
        .find(|e| e.journal_id == j_import)
        .unwrap();
    let e_legacy = rep
        .entries
        .iter()
        .find(|e| e.journal_id == j_legacy)
        .unwrap();
    assert_eq!(e_import.op_type, "import");
    assert_eq!(e_legacy.op_type, "ingest");
    assert_eq!(e_import.action, RecoverAction::RolledBack);
    assert_eq!(e_legacy.action, e_import.action);
    assert_eq!(
        db.get_journal_entry(j_legacy).unwrap().unwrap().state,
        db.get_journal_entry(j_import).unwrap().unwrap().state
    );
}

#[test]
fn recover_journal_op_group_id_scopes_strictly_to_target_group() {
    let (_dir, db, src_root, _dst_root) = seed_env();
    let data = b"GROUP-SCOPE-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "g.jpg", data);
    fs::write(src_root.join("g.jpg"), data).unwrap();

    let j_target = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "g.jpg")),
        Some(("archive", "g1.jpg")),
        &hash,
        data.len() as i64,
    );
    let j_other = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "g.jpg")),
        Some(("archive", "g2.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "UPDATE journal_history SET op_group_id = 'grp-target' WHERE id = ?1",
            params![j_target],
        )
        .unwrap();
    db.conn()
        .execute(
            "UPDATE journal_history SET op_group_id = 'grp-other' WHERE id = ?1",
            params![j_other],
        )
        .unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.scan_tmp_files = false;
    req.op_group_id = Some("grp-target");
    let rep = db.recover_journal(&req).unwrap();

    assert_eq!(rep.entries.len(), 1);
    assert_eq!(rep.entries[0].journal_id, j_target);
    assert_eq!(
        db.get_journal_entry(j_target).unwrap().unwrap().state,
        "rolled_back"
    );
    assert_eq!(
        db.get_journal_entry(j_other).unwrap().unwrap().state,
        "planned",
        "unrelated op_group_id must remain untouched"
    );
}

#[test]
fn recover_journal_op_group_id_applies_before_limit_and_scopes_health() {
    let (_dir, db, src_root, _dst_root) = seed_env();
    let data = b"GROUP-LIMIT-DATA";
    let (aid, _, fid, hash) = seed_file_record(&db, "hot", "gl.jpg", data);
    fs::write(src_root.join("gl.jpg"), data).unwrap();

    // Insert target group first (older id), then another group (newer id, first in ORDER BY id DESC)
    let j_target = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "gl.jpg")),
        Some(("archive", "gl_target.jpg")),
        &hash,
        data.len() as i64,
    );
    let j_newer_other = insert_open_journal(
        &db,
        JournalOpType::Backup,
        JournalState::Planned,
        Some(aid),
        Some(fid),
        Some(("hot", "gl.jpg")),
        Some(("archive", "gl_other.jpg")),
        &hash,
        data.len() as i64,
    );
    db.conn()
        .execute(
            "UPDATE journal_history SET op_group_id = 'grp-old-target' WHERE id = ?1",
            params![j_target],
        )
        .unwrap();
    db.conn()
        .execute(
            "UPDATE journal_history SET op_group_id = 'grp-new-other' WHERE id = ?1",
            params![j_newer_other],
        )
        .unwrap();

    let mut req = RecoverRequest::new("h1");
    req.dry_run = false;
    req.scan_tmp_files = false;
    req.op_group_id = Some("grp-old-target");
    req.limit = Some(1);
    let rep = db.recover_journal(&req).unwrap();

    assert_eq!(rep.entries.len(), 1);
    assert_eq!(rep.entries[0].journal_id, j_target);
    assert_eq!(rep.entries[0].action, RecoverAction::RolledBack);
    assert!(
        rep.readiness_after.ready,
        "scoped readiness_after should reflect grp-old-target only"
    );
    assert_eq!(
        db.get_journal_entry(j_newer_other).unwrap().unwrap().state,
        "planned",
        "newer unrelated op_group_id must remain untouched"
    );
    assert!(
        !db.check_journal_health().unwrap().ready,
        "global journal health must still see grp-new-other"
    );
}
