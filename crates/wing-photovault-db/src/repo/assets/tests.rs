use super::*;
use std::path::PathBuf;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

fn seed_storage(db: &Database, id: &str) -> i64 {
    let cfg = StorageConfig {
        id: id.to_string(),
        root: PathBuf::from(format!("/{id}")),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage_config(&cfg, false).unwrap()
}

fn seed_content(db: &Database, hash_hex: &str) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, 1024, 'image', 'jpeg', 1000)",
            params![hash_hex],
        )
        .unwrap();
    let cid = db.conn().last_insert_rowid();
    db.conn()
        .execute(
            "INSERT INTO content_metadata (content_id, extractor, extracted_at)
                 VALUES (?1, 'native', 1000)",
            params![cid],
        )
        .unwrap();
    cid
}

fn seed_file(
    db: &Database,
    storage_key: i64,
    rel_path: &str,
    content_id: i64,
    asset_id: Option<i64>,
) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 )
                 VALUES (?1, ?2, 'a.jpg', 'a', '.jpg', 1024, 1000, ?3, ?4, 'original', 'present', 1000, 1000)",
            params![storage_key, rel_path, content_id, asset_id],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

fn seed_retained(
    db: &Database,
    event_id: i64,
    storage_key: i64,
    held_path: &str,
    content_id: i64,
    asset_id: Option<i64>,
) {
    db.conn()
        .execute(
            "INSERT INTO retention_history (
                    event_id, kind, legacy_id, storage, original_path, original_role,
                    held_path, hash_algo, hash_hex, bytes, reason, entered
                 )
                 VALUES (?1, 'trash', ?1, 's1', 'orig.jpg', 'original', ?2, 'blake3', 'hh', 1024, 'test', 1000)",
            params![event_id, held_path],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO retained (event_id, storage_key, held_path, asset_id, content_id, restore_role)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'original')",
            params![event_id, storage_key, held_path, asset_id, content_id],
        )
        .unwrap();
}

#[test]
fn multi_copy_cascade_single_unlink_refused_full_unlink_and_remerge() {
    let db = Database::open_in_memory().unwrap();
    let sk1 = seed_storage(&db, "hot_1");
    let sk2 = seed_storage(&db, "backup_1");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let c1 = seed_content(&db, "aaaa1111");

    // Assign c1 -> a1, bind 2 file copies + 1 retained copy + 1 undetermined (NULL) file.
    db.assign_content_to_asset(c1, a1.id).unwrap();
    let f1 = seed_file(&db, sk1, "2026/a.jpg", c1, Some(a1.id));
    let f2 = seed_file(&db, sk2, "2026/a.jpg", c1, Some(a1.id));
    let f_undetermined = seed_file(&db, sk1, "2026/unlinked.jpg", c1, None);
    seed_retained(&db, 1, sk1, ".trash/a.jpg", c1, Some(a1.id));
    // D5 automatically populates `chosen` when c1 is assigned to a1.
    assert_eq!(db.get_chosen_content(a1.id).unwrap(), Some(c1));

    // 1. Two-parent conflict rejected: cannot bind f_undetermined to a2 while c1 belongs to a1.
    assert!(db.bind_file_to_asset(f_undetermined, a2.id).is_err());

    // 2. Single-copy unlink MUST be refused while multiple confirmed copies exist.
    let err = db.unlink_single_file_copy(f1).unwrap_err();
    assert!(err.to_string().contains("refusing single-copy unlink"));

    // 3. Moving c1 -> a2 clears `chosen` and cascades atomically to ALL confirmed copies + retained,
    //    while leaving the undetermined (NULL) copy untouched.
    let gen_before = db.catalog_generation().unwrap();
    let mv = db.assign_content_to_asset(c1, a2.id).unwrap();
    assert_eq!(mv.previous_asset_id, Some(a1.id));
    assert_eq!(mv.target_asset_id, a2.id);
    assert_eq!(mv.files_cascaded, 2);
    assert_eq!(mv.retained_cascaded, 1);
    assert_eq!(mv.new_catalog_generation, gen_before + 1);

    let f1_a: Option<i64> = db
        .conn()
        .query_row("SELECT asset_id FROM files WHERE id = ?1", [f1], |r| r.get(0))
        .unwrap();
    let f2_a: Option<i64> = db
        .conn()
        .query_row("SELECT asset_id FROM files WHERE id = ?1", [f2], |r| r.get(0))
        .unwrap();
    let f_und_a: Option<i64> = db
        .conn()
        .query_row(
            "SELECT asset_id FROM files WHERE id = ?1",
            [f_undetermined],
            |r| r.get(0),
        )
        .unwrap();
    let ret_a: Option<i64> = db
        .conn()
        .query_row("SELECT asset_id FROM retained WHERE event_id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(f1_a, Some(a2.id));
    assert_eq!(f2_a, Some(a2.id));
    assert_eq!(f_und_a, None);
    assert_eq!(ret_a, Some(a2.id));

    // 4. Full unlink detaches all copies cleanly (child asset_ids NULLed before deleting asset_contents).
    let unlinked = db.unlink_content_all_copies(c1).unwrap();
    assert_eq!(unlinked.previous_asset_id, Some(a2.id));
    assert_eq!(unlinked.files_unlinked, 2);
    assert_eq!(unlinked.retained_unlinked, 1);
    assert_eq!(db.get_content_asset(c1).unwrap(), None);

    // 5. Re-merge: bind f1 and f2 back to a1 -> succeeds cleanly.
    db.bind_file_to_asset(f1, a1.id).unwrap();
    db.bind_file_to_asset(f2, a1.id).unwrap();
    assert_eq!(db.get_content_asset(c1).unwrap(), Some(a1.id));
    assert!(db.foreign_key_check().unwrap().is_empty());
}

#[test]
fn merge_alias_chains_cycle_rejection_reissue_prevention_and_no_double_count_for_17_sources() {
    let db = Database::open_in_memory().unwrap();
    let sk1 = seed_storage(&db, "hot_1");

    // Create 1 final target + 17 source assets (matching B10-3 17 merged sources case).
    let target = db
        .create_asset(&CreateAssetInput {
            public_id: Some("pub-target".into()),
            rating: 5,
            pick_status: Some("pick".into()),
            is_favorite: true,
            hot_pinned: true,
            ..Default::default()
        })
        .unwrap();

    let mut sources = Vec::new();
    for i in 1..=17 {
        let src = db
            .create_asset(&CreateAssetInput {
                public_id: Some(format!("pub-src-{i:02}")),
                ..Default::default()
            })
            .unwrap();
        let cid = seed_content(&db, &format!("hash-{i:02}"));
        db.assign_content_to_asset(cid, src.id).unwrap();
        seed_file(&db, sk1, &format!("2026/f_{i:02}.mp4"), cid, Some(src.id));
        sources.push((src, cid));
    }
    assert_eq!(db.count_live_assets().unwrap(), 18);

    // Chain test: merge src_01 -> src_02 first, then merge src_02 -> target!
    let m1 = db.merge_assets(sources[0].0.id, sources[1].0.id).unwrap();
    assert_eq!(m1.contents_moved, 1);
    assert_eq!(m1.redirects_repointed, 0);

    let m2 = db.merge_assets(sources[1].0.id, target.id).unwrap();
    assert_eq!(m2.contents_moved, 2);
    assert_eq!(m2.redirects_repointed, 1, "existing alias must flatten onto final target");

    // Merge remaining 15 sources into target.
    for (src, _) in &sources[2..] {
        db.merge_assets(src.id, target.id).unwrap();
    }

    // 1. Live asset count and list MUST be 1 (zero double-counting of the 17 aliases!).
    assert_eq!(db.count_live_assets().unwrap(), 1);
    assert_eq!(db.list_live_assets().unwrap().len(), 1);
    assert_eq!(db.list_redirects_for_asset(target.id).unwrap().len(), 17);
    assert_eq!(db.list_asset_contents(target.id).unwrap().len(), 17);

    // 2. Every old public_id AND old internal ID resolves directly to `target` with preserved snapshot.
    for (src, _) in &sources {
        let by_pub = db
            .resolve_asset_by_public_id(&src.public_id)
            .unwrap()
            .unwrap();
        assert_eq!(by_pub.asset.id, target.id);
        assert_eq!(by_pub.asset.public_id, "pub-target");
        let redir = by_pub.via_redirect.unwrap();
        assert_eq!(redir.old_id, src.id);
        assert_eq!(redir.asset_id, target.id);
        let snap: AssetRow = serde_json::from_str(&redir.snapshot_json).unwrap();
        assert_eq!(snap.id, src.id);
        assert_eq!(snap.public_id, src.public_id);

        let by_id = db.resolve_asset_by_id(src.id).unwrap().unwrap();
        assert_eq!(by_id.asset.id, target.id);
    }

    // 3. Self-merge (cycle) and re-merging an already-redirected source are rejected.
    assert!(db.merge_assets(target.id, target.id).is_err());
    assert!(db.merge_assets(sources[0].0.id, target.id).is_err());
    assert!(db.merge_assets(target.id, sources[0].0.id).is_err());

    // 4. Reusing a retired public_id or old_id is rejected by `protect_alias` trigger.
    assert!(db
        .create_asset(&CreateAssetInput {
            public_id: Some("pub-src-01".into()),
            ..Default::default()
        })
        .is_err());

    // 5. Permanent alias deletion and identity mutation are rejected by triggers.
    assert!(db
        .conn()
        .execute("DELETE FROM asset_redirects WHERE old_id = ?1", [sources[0].0.id])
        .is_err());
    assert!(db
        .conn()
        .execute(
            "UPDATE assets SET public_id = 'mutated' WHERE id = ?1",
            [target.id]
        )
        .is_err());
    assert!(db.foreign_key_check().unwrap().is_empty());
}

#[test]
fn merge_stops_on_rating_pick_favorite_pinned_override_and_pending_journal_conflicts() {
    let db = Database::open_in_memory().unwrap();
    let target = db
        .create_asset(&CreateAssetInput {
            rating: 4,
            pick_status: Some("pick".into()),
            is_favorite: false,
            hot_pinned: false,
            ..Default::default()
        })
        .unwrap();

    // Rating conflict (source=3 vs target=4)
    let src_rating = db
        .create_asset(&CreateAssetInput {
            rating: 3,
            ..Default::default()
        })
        .unwrap();
    assert!(db
        .merge_assets(src_rating.id, target.id)
        .unwrap_err()
        .to_string()
        .contains("rating conflict"));

    // Pick status conflict (source='reject' vs target='pick')
    let src_pick = db
        .create_asset(&CreateAssetInput {
            pick_status: Some("reject".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(db
        .merge_assets(src_pick.id, target.id)
        .unwrap_err()
        .to_string()
        .contains("pick_status conflict"));

    // Favorite conflict (source=true vs target=false)
    let src_fav = db
        .create_asset(&CreateAssetInput {
            is_favorite: true,
            ..Default::default()
        })
        .unwrap();
    assert!(db
        .merge_assets(src_fav.id, target.id)
        .unwrap_err()
        .to_string()
        .contains("is_favorite conflict"));

    // Hot-pinned conflict (source=true vs target=false)
    let src_pin = db
        .create_asset(&CreateAssetInput {
            hot_pinned: true,
            ..Default::default()
        })
        .unwrap();
    assert!(db
        .merge_assets(src_pin.id, target.id)
        .unwrap_err()
        .to_string()
        .contains("hot_pinned conflict"));

    // Metadata override conflict
    let src_ov = db.create_asset(&CreateAssetInput::default()).unwrap();
    db.conn()
        .execute(
            "INSERT INTO metadata_overrides (asset_id, field, origin, value_json, updated_at)
                 VALUES (?1, 'lens_model', 'user', '\"RF 50mm\"', 1000)",
            params![src_ov.id],
        )
        .unwrap();
    assert!(db
        .merge_assets(src_ov.id, target.id)
        .unwrap_err()
        .to_string()
        .contains("metadata_overrides conflict"));

    // Pending journal reference blocks merge
    let src_j = db.create_asset(&CreateAssetInput::default()).unwrap();
    db.conn()
        .execute(
            "INSERT INTO journal_history (op_group_id, op_type, state, asset_id, created_at, updated_at)
                 VALUES ('g1', 'move', 'planned', ?1, 1000, 1000)",
            params![src_j.id],
        )
        .unwrap();
    let jid = db.conn().last_insert_rowid();
    db.conn()
        .execute(
            "INSERT INTO journal_pending (id, asset_id) VALUES (?1, ?2)",
            params![jid, src_j.id],
        )
        .unwrap();
    assert!(db
        .merge_assets(src_j.id, target.id)
        .unwrap_err()
        .to_string()
        .contains("pending journal"));

    // All conflicting sources must still be alive (rolled back cleanly).
    assert_eq!(db.count_live_assets().unwrap(), 7);
    assert!(db.list_redirects_for_asset(target.id).unwrap().is_empty());
}

#[test]
fn mid_transaction_failure_rolls_back_all_copies_unchanged() {
    let db = Database::open_in_memory().unwrap();
    let sk1 = seed_storage(&db, "hot_1");
    let sk2 = seed_storage(&db, "backup_1");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let c1 = seed_content(&db, "cccc3333");

    db.assign_content_to_asset(c1, a1.id).unwrap();
    let f1 = seed_file(&db, sk1, "2026/c.jpg", c1, Some(a1.id));
    let f2 = seed_file(&db, sk2, "2026/c.jpg", c1, Some(a1.id));

    // Inject a temporary trigger that aborts when catalog_meta is updated (last step of tx).
    db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_gen_bump BEFORE UPDATE ON catalog_meta
                 BEGIN SELECT RAISE(ABORT, 'simulated mid-tx failure'); END;",
        )
        .unwrap();

    assert!(db.assign_content_to_asset(c1, a2.id).is_err());

    // Verify ALL copies AND asset_contents rolled back to a1 unchanged!
    assert_eq!(db.get_content_asset(c1).unwrap(), Some(a1.id));
    for fid in [f1, f2] {
        let aid: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM files WHERE id = ?1", [fid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(aid, Some(a1.id), "file #{fid} was not rolled back");
    }
}

#[test]
fn review_item1_pending_journal_blocks_move_unlink_and_file_only_merge_until_completed() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");
    let a = db.create_asset(&CreateAssetInput::default()).unwrap();
    let b = db.create_asset(&CreateAssetInput::default()).unwrap();
    let c = seed_content(&db, "pend1111");

    db.assign_content_to_asset(c, a.id).unwrap();
    let f = seed_file(&db, sk, "2026/pending.jpg", c, Some(a.id));
    // `assign_content_to_asset` automatically sets `chosen` to c; verify it stays intact on refusal.
    assert_eq!(db.get_chosen_content(a.id).unwrap(), Some(c));

    // Register a planned move in journal_history + journal_pending (asset_id=A, file_id=F).
    db.conn()
        .execute(
            "INSERT INTO journal_history (op_group_id, op_type, state, asset_id, file_id, created_at, updated_at)
                 VALUES ('g-move', 'move', 'planned', ?1, ?2, 1000, 1000)",
            params![a.id, f],
        )
        .unwrap();
    let jid1 = db.conn().last_insert_rowid();
    db.conn()
        .execute(
            "INSERT INTO journal_pending (id, asset_id, file_id) VALUES (?1, ?2, ?3)",
            params![jid1, a.id, f],
        )
        .unwrap();

    let gen_before = db.catalog_generation().unwrap();

    // Both move and unlink MUST be refused while pending journal references F.
    assert!(db
        .assign_content_to_asset(c, b.id)
        .unwrap_err()
        .to_string()
        .contains("pending journal"));
    assert!(db
        .unlink_content_all_copies(c)
        .unwrap_err()
        .to_string()
        .contains("pending journal"));
    assert!(db
        .unlink_single_file_copy(f)
        .unwrap_err()
        .to_string()
        .contains("pending journal"));

    // Membership, file asset_id, chosen, and catalog_generation must all be unchanged.
    assert_eq!(db.get_content_asset(c).unwrap(), Some(a.id));
    let f_asset: Option<i64> = db
        .conn()
        .query_row("SELECT asset_id FROM files WHERE id = ?1", [f], |r| r.get(0))
        .unwrap();
    assert_eq!(f_asset, Some(a.id));
    let chosen_c: Option<i64> = db
        .conn()
        .query_row("SELECT content_id FROM chosen WHERE asset_id = ?1", [a.id], |r| {
            r.get(0)
        })
        .optional()
        .unwrap();
    assert_eq!(chosen_c, Some(c));
    assert_eq!(db.catalog_generation().unwrap(), gen_before);

    // Replace with a file_id-ONLY pending row (asset_id IS NULL): merge_assets MUST also refuse.
    db.conn()
        .execute(
            "UPDATE journal_pending SET asset_id = NULL WHERE id = ?1",
            params![jid1],
        )
        .unwrap();
    assert!(db
        .merge_assets(a.id, b.id)
        .unwrap_err()
        .to_string()
        .contains("pending journal"));
    assert_eq!(db.count_live_assets().unwrap(), 2);
    assert_eq!(db.get_content_asset(c).unwrap(), Some(a.id));
    assert_eq!(db.catalog_generation().unwrap(), gen_before);

    // Complete the pending operation (terminal transition removes journal_pending row).
    db.conn()
        .execute("DELETE FROM journal_pending WHERE id = ?1", params![jid1])
        .unwrap();
    db.conn()
        .execute(
            "UPDATE journal_history SET state = 'committed', updated_at = 2000 WHERE id = ?1",
            params![jid1],
        )
        .unwrap();

    // Retrying move, unlink, and merge now succeeds cleanly!
    let moved = db.assign_content_to_asset(c, b.id).unwrap();
    assert_eq!(moved.files_cascaded, 1);
    assert_eq!(db.get_content_asset(c).unwrap(), Some(b.id));

    let unlinked = db.unlink_content_all_copies(c).unwrap();
    assert_eq!(unlinked.files_unlinked, 1);
    assert_eq!(db.get_content_asset(c).unwrap(), None);

    let merged = db.merge_assets(a.id, b.id).unwrap();
    assert_eq!(merged.target_asset_id, b.id);
    assert_eq!(db.count_live_assets().unwrap(), 1);
}

#[test]
fn review_item2_create_asset_enforces_d3b_subsec_and_offset_validation() {
    let db = Database::open_in_memory().unwrap();
    let gen_before = db.catalog_generation().unwrap();

    // Empty string, non-digits, whitespace, and >=10 digits MUST be rejected before INSERT.
    for bad_subsec in ["", "12a", " 07", "07 ", "1234567890"] {
        let err = db
            .create_asset(&CreateAssetInput {
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some(bad_subsec.into()),
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("captured_subsec"),
            "expected captured_subsec error for '{bad_subsec}', got: {err}"
        );
    }

    // Out-of-range offset MUST also be rejected before INSERT.
    let err = db
        .create_asset(&CreateAssetInput {
            captured_offset_minutes: Some(1440),
            ..Default::default()
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("captured_offset_minutes"), "got: {err}");

    // Live asset count and catalog_generation must be unchanged after all rejections.
    assert_eq!(db.count_live_assets().unwrap(), 0);
    assert_eq!(db.catalog_generation().unwrap(), gen_before);

    // Valid leading-zero subsec and explicit UTC 0 offset MUST be preserved verbatim.
    let ok_asset = db
        .create_asset(&CreateAssetInput {
            captured_at: Some("2026-06-01T12:00:00".into()),
            captured_subsec: Some("007".into()),
            captured_offset_minutes: Some(0),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ok_asset.captured_subsec.as_deref(), Some("007"));
    assert_eq!(ok_asset.captured_offset_minutes, Some(0));
    assert_eq!(db.count_live_assets().unwrap(), 1);
    assert_eq!(db.catalog_generation().unwrap(), gen_before + 1);
}

#[test]
fn review_item3_merge_rejects_non_finite_real_values_before_snapshot() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");
    let src = db.create_asset(&CreateAssetInput::default()).unwrap();
    let dst = db.create_asset(&CreateAssetInput::default()).unwrap();
    let c = seed_content(&db, "inf99999");
    db.assign_content_to_asset(c, src.id).unwrap();
    let f = seed_file(&db, sk, "2026/inf.jpg", c, Some(src.id));

    // Inject non-finite f64::INFINITY into assets.gps_lat (simulating corrupt/abnormal REAL).
    db.conn()
        .execute(
            "UPDATE assets SET gps_lat = ?1 WHERE id = ?2",
            params![f64::INFINITY, src.id],
        )
        .unwrap();

    let gen_before = db.catalog_generation().unwrap();
    let err = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
    assert!(
        err.contains("gps_lat") && err.contains(&format!("#{}", src.id)),
        "error must report column name and asset id, got: {err}"
    );

    // Also test NEG_INFINITY on another REAL column (focal_length_mm).
    db.conn()
        .execute(
            "UPDATE assets SET gps_lat = NULL, focal_length_mm = ?1 WHERE id = ?2",
            params![f64::NEG_INFINITY, src.id],
        )
        .unwrap();
    let err2 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
    assert!(
        err2.contains("focal_length_mm") && err2.contains(&format!("#{}", src.id)),
        "error must report column name and asset id, got: {err2}"
    );

    // Source row, membership, file asset_id, redirects, and catalog_generation must be unchanged.
    assert_eq!(db.count_live_assets().unwrap(), 2);
    assert!(db.resolve_asset_by_id(src.id).unwrap().unwrap().via_redirect.is_none());
    assert_eq!(db.get_content_asset(c).unwrap(), Some(src.id));
    let f_asset: Option<i64> = db
        .conn()
        .query_row("SELECT asset_id FROM files WHERE id = ?1", [f], |r| r.get(0))
        .unwrap();
    assert_eq!(f_asset, Some(src.id));
    assert!(db.list_redirects_for_asset(dst.id).unwrap().is_empty());
    assert_eq!(db.catalog_generation().unwrap(), gen_before);
}

#[test]
fn rereview_merge_rejects_non_boolean_flag_values_on_source_or_target() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");
    let src = db
        .create_asset(&CreateAssetInput {
            is_favorite: true,
            hot_pinned: true,
            ..Default::default()
        })
        .unwrap();
    let dst = db
        .create_asset(&CreateAssetInput {
            is_favorite: true,
            hot_pinned: true,
            ..Default::default()
        })
        .unwrap();
    let c = seed_content(&db, "flag7777");
    db.assign_content_to_asset(c, src.id).unwrap();
    let f = seed_file(&db, sk, "2026/flag.jpg", c, Some(src.id));

    let gen_before = db.catalog_generation().unwrap();

    // 1. Source is_favorite = 2 alone
    db.conn()
        .execute(
            "UPDATE assets SET is_favorite = 2, hot_pinned = 1 WHERE id = ?1",
            params![src.id],
        )
        .unwrap();
    let err1 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
    assert!(
        err1.contains(&format!("#{}", src.id))
            && err1.contains("is_favorite")
            && err1.contains("2"),
        "unexpected error: {err1}"
    );

    // 2. Source hot_pinned = -1 alone
    db.conn()
        .execute(
            "UPDATE assets SET is_favorite = 1, hot_pinned = -1 WHERE id = ?1",
            params![src.id],
        )
        .unwrap();
    let err2 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
    assert!(
        err2.contains(&format!("#{}", src.id))
            && err2.contains("hot_pinned")
            && err2.contains("-1"),
        "unexpected error: {err2}"
    );

    // Restore source to valid 0/1, then corrupt target individually.
    db.conn()
        .execute(
            "UPDATE assets SET is_favorite = 1, hot_pinned = 1 WHERE id = ?1",
            params![src.id],
        )
        .unwrap();

    // 3. Target is_favorite = 2 alone
    db.conn()
        .execute(
            "UPDATE assets SET is_favorite = 2, hot_pinned = 1 WHERE id = ?1",
            params![dst.id],
        )
        .unwrap();
    let err3 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
    assert!(
        err3.contains(&format!("#{}", dst.id))
            && err3.contains("is_favorite")
            && err3.contains("2"),
        "unexpected error: {err3}"
    );

    // 4. Target hot_pinned = -1 alone
    db.conn()
        .execute(
            "UPDATE assets SET is_favorite = 1, hot_pinned = -1 WHERE id = ?1",
            params![dst.id],
        )
        .unwrap();
    let err4 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
    assert!(
        err4.contains(&format!("#{}", dst.id))
            && err4.contains("hot_pinned")
            && err4.contains("-1"),
        "unexpected error: {err4}"
    );

    // Verify source row, membership, file asset_id, redirects, and catalog_generation are unchanged.
    assert_eq!(db.count_live_assets().unwrap(), 2);
    assert!(db
        .resolve_asset_by_id(src.id)
        .unwrap()
        .unwrap()
        .via_redirect
        .is_none());
    assert_eq!(db.get_content_asset(c).unwrap(), Some(src.id));
    let f_asset: Option<i64> = db
        .conn()
        .query_row("SELECT asset_id FROM files WHERE id = ?1", [f], |r| r.get(0))
        .unwrap();
    assert_eq!(f_asset, Some(src.id));
    assert!(db.list_redirects_for_asset(dst.id).unwrap().is_empty());
    assert_eq!(db.catalog_generation().unwrap(), gen_before);
}
