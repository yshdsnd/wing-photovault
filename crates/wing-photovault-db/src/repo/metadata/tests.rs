use super::*;
use rusqlite::params;
use wing_photovault_core::model::ExtractedMetadata;
use crate::repo::assets::CreateAssetInput;
use crate::Database;

fn seed_storage(db: &Database, id: &str) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO storage_config (id, media_type, tier, created_at, updated_at, retired)
                 VALUES (?1, 'ssd', 'hot', 1000, 1000, 0)",
            params![id],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

fn seed_content_only(
    db: &Database,
    hash_hex: &str,
    media_kind: &str,
    format: &str,
) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, 4096, ?2, ?3, 1000)",
            params![hash_hex, media_kind, format],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

fn seed_file_with_role(
    db: &Database,
    storage_key: i64,
    rel_path: &str,
    content_id: i64,
    asset_id: Option<i64>,
    role: &str,
) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 ) VALUES (?1, ?2, 'f.dat', 'f', '.dat', 4096, 1000, ?3, ?4, ?5, 'present', 1000, 1000)",
            params![storage_key, rel_path, content_id, asset_id, role],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

#[test]
fn representative_selection_handles_1s_diff_subsec_mismatch_offset_conflict_and_thm_exclusion() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");
    let a = db.create_asset(&CreateAssetInput::default()).unwrap();

    // 1. THM / XMP sidecars are excluded even if they have full metadata.
    let c_thm = seed_content_only(&db, "0001thm", "other", "thm");
    db.assign_content_to_asset(c_thm, a.id).unwrap();
    seed_file_with_role(&db, sk, "IMG_0001.THM", c_thm, Some(a.id), "original");
    let rep = db
        .upsert_content_metadata(
            c_thm,
            &ExtractedMetadata {
                extractor: "native-thm".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                camera_model: Some("Canon EOS 20D".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(rep.chosen_content_id, None);
    assert_eq!(db.get_chosen_content(a.id).unwrap(), None);

    // 2. Original RAW (no subsec, no offset) vs Original JPEG (SAME second, has subsec + offset +09:00):
    //    Stage 1 picks RAW, Stage 2 refines to JPEG because same second & no contradiction!
    let c_raw = seed_content_only(&db, "0002raw", "raw", "cr3");
    let c_jpg = seed_content_only(&db, "0003jpg", "image", "jpg");
    db.assign_content_to_asset(c_raw, a.id).unwrap();
    db.assign_content_to_asset(c_jpg, a.id).unwrap();
    seed_file_with_role(&db, sk, "IMG_0001.CR3", c_raw, Some(a.id), "original");
    seed_file_with_role(&db, sk, "IMG_0001.JPG", c_jpg, Some(a.id), "original");

    db.upsert_content_metadata(
        c_raw,
        &ExtractedMetadata {
            extractor: "native-cr3".into(),
            captured_at: Some("2026-06-01T12:00:00".into()),
            camera_model: Some("Canon EOS R5".into()),
            lens_model: Some("RF24-70mm".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let rep2 = db
        .upsert_content_metadata(
            c_jpg,
            &ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some("07".into()),
                captured_offset_minutes: Some(540),
                camera_model: Some("Canon EOS R5".into()),
                lens_model: Some("RF24-70mm".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(rep2.chosen_content_id, Some(c_jpg));
    assert_eq!(rep2.offset_conflict, None);
    let live = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live.captured_subsec.as_deref(), Some("07"));
    assert_eq!(live.captured_offset_minutes, Some(540));

    // 3. 1-second difference: JPEG is 1 second later -> Stage 2 MUST NOT refine to JPEG;
    //    RAW stays representative and does NOT inherit JPEG's offset or subsec!
    let rep3 = db
        .upsert_content_metadata(
            c_jpg,
            &ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2026-06-01T12:00:01".into()),
                captured_subsec: Some("07".into()),
                captured_offset_minutes: Some(540),
                camera_model: Some("Canon EOS R5".into()),
                lens_model: Some("RF24-70mm".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(rep3.chosen_content_id, Some(c_raw));
    let live3 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live3.captured_at.as_deref(), Some("2026-06-01T12:00:00"));
    assert_eq!(live3.captured_subsec, None);
    assert_eq!(live3.captured_offset_minutes, None);

    // 4. Subsec mismatch on same second + known offset conflict (+09:00 vs -05:00):
    //    RAW has subsec "07" and offset +540; JPEG has subsec "7" (NOT equal to "07"!) and offset -300.
    //    Stage 2 must NOT switch to JPEG, and offset_conflict MUST be reported!
    db.upsert_content_metadata(
        c_raw,
        &ExtractedMetadata {
            extractor: "native-cr3".into(),
            captured_at: Some("2026-06-01T12:00:00".into()),
            captured_subsec: Some("07".into()),
            captured_offset_minutes: Some(540),
            camera_model: Some("Canon EOS R5".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let rep4 = db
        .upsert_content_metadata(
            c_jpg,
            &ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some("7".into()),
                captured_offset_minutes: Some(-300),
                camera_model: Some("Canon EOS R5".into()),
                lens_model: Some("RF24-70mm".into()),
                camera_serial: Some("SER1".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(rep4.chosen_content_id, Some(c_raw));
    let conflict = rep4.offset_conflict.expect("offset conflict must be reported");
    assert_eq!(conflict.asset_id, a.id);
    assert_eq!(conflict.conflicting_offsets, vec![(c_raw, 540), (c_jpg, -300)]);
}

#[test]
fn overrides_distinguish_explicit_null_preserve_raw_json_and_enforce_legacy_protection_lifecycle() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");

    // Simulate a migrated Asset (D11 state): c1 is assigned with matching initial EXIF,
    // chosen = c1, and legacy_protected = 1 (no legacy override rows yet because values match).
    let a = db
        .create_asset(&CreateAssetInput {
            captured_at: Some("2026-05-01T10:00:00".into()),
            camera_model: Some("Migrated Camera".into()),
            lens_model: Some("Migrated Lens".into()),
            ..Default::default()
        })
        .unwrap();
    let c1 = seed_content_only(&db, "aabb1111", "raw", "cr3");
    db.assign_content_to_asset(c1, a.id).unwrap();
    seed_file_with_role(&db, sk, "IMG_1.CR3", c1, Some(a.id), "original");
    db.upsert_content_metadata(
        c1,
        &ExtractedMetadata {
            extractor: "native-cr3".into(),
            captured_at: Some("2026-05-01T10:00:00".into()),
            camera_model: Some("Migrated Camera".into()),
            lens_model: Some("Migrated Lens".into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.conn()
        .execute(
            "UPDATE assets SET legacy_protected = 1 WHERE id = ?1",
            params![a.id],
        )
        .unwrap();
    assert!(db.list_metadata_overrides(a.id).unwrap().is_empty());

    // 1. Re-extraction with different lens_model: because legacy_protected=1,
    //    old effective lens_model ("Migrated Lens") is snapshotted into origin='legacy'
    //    and effective value stays "Migrated Lens"!
    let rep1 = db
        .upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "exiftool".into(),
                captured_at: Some("2026-05-01T10:00:00".into()),
                camera_model: Some("Migrated Camera".into()),
                lens_model: Some("Extracted Lens V1".into()),
                raw_json: Some(r#"{"LensModel":"Extracted Lens V1"}"#.into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert!(rep1.legacy_fields_protected.contains(&"lens_model".to_string()));
    let live1 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live1.lens_model.as_deref(), Some("Migrated Lens"));

    // 2. Second re-extraction with yet another lens_model MUST NOT overwrite the existing legacy row!
    db.upsert_content_metadata(
        c1,
        &ExtractedMetadata {
            extractor: "exiftool".into(),
            captured_at: Some("2026-05-01T10:00:00".into()),
            camera_model: Some("Migrated Camera".into()),
            lens_model: Some("Extracted Lens V2".into()),
            raw_json: Some(r#"{"LensModel":"Extracted Lens V2"}"#.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let live2 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live2.lens_model.as_deref(), Some("Migrated Lens"));

    // 3. User override on camera_model (which previously matched chosen and had no legacy row yet):
    //    snapshots "Migrated Camera" to legacy BEFORE writing user override (explicit NULL!).
    //    raw_json on content_metadata MUST remain untouched!
    db.set_user_override(a.id, MetadataField::CameraModel, &MetadataValue::Text(None))
        .unwrap();
    let live3 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live3.camera_model, None, "explicit NULL user override must clear camera_model");
    let raw_json: Option<String> = db
        .conn()
        .query_row(
            "SELECT raw_json FROM content_metadata WHERE content_id = ?1",
            [c1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw_json.as_deref(), Some(r#"{"LensModel":"Extracted Lens V2"}"#));

    // 4. Clearing user override on camera_model reverts to legacy ("Migrated Camera")!
    db.clear_user_override(a.id, MetadataField::CameraModel)
        .unwrap();
    let live4 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live4.camera_model.as_deref(), Some("Migrated Camera"));

    // 5. Explicit clear_legacy_protection removes legacy_protected=0 AND all legacy rows together,
    //    recomputing from user > chosen ("Extracted Lens V2").
    db.clear_legacy_protection(a.id).unwrap();
    let live5 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert!(!live5.legacy_protected);
    assert_eq!(live5.lens_model.as_deref(), Some("Extracted Lens V2"));
    assert!(db.list_metadata_overrides(a.id).unwrap().is_empty());

    // 6. Re-protection prevention: a subsequent re-extraction changes lens_model directly
    //    and MUST NOT create any new legacy override rows!
    let rep6 = db
        .upsert_content_metadata(
            c1,
            &ExtractedMetadata {
                extractor: "exiftool".into(),
                captured_at: Some("2026-05-01T10:00:00".into()),
                camera_model: Some("New Camera".into()),
                lens_model: Some("Extracted Lens V3".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert!(rep6.legacy_fields_protected.is_empty());
    assert!(db.list_metadata_overrides(a.id).unwrap().is_empty());
    let live6 = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(live6.lens_model.as_deref(), Some("Extracted Lens V3"));
    assert_eq!(live6.camera_model.as_deref(), Some("New Camera"));
}

#[test]
fn representative_disappearance_and_only_affected_asset_recomputed_with_strict_field_validation() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();

    let c1 = seed_content_only(&db, "cc1111", "raw", "cr3");
    let c2 = seed_content_only(&db, "cc2222", "raw", "cr3");
    db.assign_content_to_asset(c1, a1.id).unwrap();
    db.assign_content_to_asset(c2, a2.id).unwrap();
    seed_file_with_role(&db, sk, "A1.CR3", c1, Some(a1.id), "original");
    seed_file_with_role(&db, sk, "A2.CR3", c2, Some(a2.id), "original");

    db.upsert_content_metadata(
        c1,
        &ExtractedMetadata {
            extractor: "native-cr3".into(),
            camera_model: Some("Cam A1".into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.upsert_content_metadata(
        c2,
        &ExtractedMetadata {
            extractor: "native-cr3".into(),
            camera_model: Some("Cam A2".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let a2_updated_before = db.resolve_asset_by_id(a2.id).unwrap().unwrap().asset.updated_at;

    // Add user override on a1.lens_model, then unlink c1 (representative disappears!).
    db.set_user_override(
        a1.id,
        MetadataField::LensModel,
        &MetadataValue::Text(Some("User Kept Lens".into())),
    )
    .unwrap();
    db.unlink_content_all_copies(c1).unwrap();

    // a1 has no chosen, camera_model becomes NULL, but user override lens_model is preserved!
    assert_eq!(db.get_chosen_content(a1.id).unwrap(), None);
    let a1_after = db.resolve_asset_by_id(a1.id).unwrap().unwrap().asset;
    assert_eq!(a1_after.camera_model, None);
    assert_eq!(a1_after.lens_model.as_deref(), Some("User Kept Lens"));

    // Unaffected asset a2 was NOT touched!
    let a2_after = db.resolve_asset_by_id(a2.id).unwrap().unwrap().asset;
    assert_eq!(a2_after.updated_at, a2_updated_before);
    assert_eq!(a2_after.camera_model.as_deref(), Some("Cam A2"));

    // Unknown field name & invalid override types MUST be rejected.
    assert!(MetadataField::parse("rating").is_err());
    assert!(db
        .set_user_override(a1.id, MetadataField::Iso, &MetadataValue::Text(Some("400".into())))
        .is_err());
    assert!(db
        .set_user_override(a1.id, MetadataField::GpsLat, &MetadataValue::Real(Some(f64::INFINITY)))
        .is_err());
    assert!(db
        .set_user_override(
            a1.id,
            MetadataField::Capture,
            &MetadataValue::Capture(CaptureOverrideValue {
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some("1234567890".into()),
                captured_offset_minutes: None,
            }),
        )
        .is_err());
}

#[test]
fn review_item1_same_value_and_null_user_override_preserve_legacy_protection_until_explicit_clear() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");

    // Migrated Asset: camera_model = Some("A"), lens_model = None, legacy_protected = 1, no legacy rows yet.
    let a = db
        .create_asset(&CreateAssetInput {
            camera_model: Some("A".into()),
            lens_model: None,
            ..Default::default()
        })
        .unwrap();
    let c1 = seed_content_only(&db, "leg1111", "raw", "cr3");
    db.assign_content_to_asset(c1, a.id).unwrap();
    seed_file_with_role(&db, sk, "IMG_L1.CR3", c1, Some(a.id), "original");
    db.upsert_content_metadata(
        c1,
        &ExtractedMetadata {
            extractor: "native-cr3".into(),
            camera_model: Some("A".into()),
            lens_model: None,
            ..Default::default()
        },
    )
    .unwrap();
    db.conn()
        .execute(
            "UPDATE assets SET legacy_protected = 1 WHERE id = ?1",
            params![a.id],
        )
        .unwrap();

    // 1. User sets SAME non-null value ("A") on camera_model AND SAME explicit NULL on lens_model.
    db.set_user_override(
        a.id,
        MetadataField::CameraModel,
        &MetadataValue::Text(Some("A".into())),
    )
    .unwrap();
    db.set_user_override(a.id, MetadataField::LensModel, &MetadataValue::Text(None))
        .unwrap();

    // 2. Original EXIF is re-extracted with different values ("B" and "Lens B").
    db.upsert_content_metadata(
        c1,
        &ExtractedMetadata {
            extractor: "exiftool".into(),
            camera_model: Some("B".into()),
            lens_model: Some("Lens B".into()),
            ..Default::default()
        },
    )
    .unwrap();

    // 3. Clearing user overrides MUST fall back to protected legacy values ("A" and NULL), NOT "B"!
    db.clear_user_override(a.id, MetadataField::CameraModel)
        .unwrap();
    db.clear_user_override(a.id, MetadataField::LensModel)
        .unwrap();
    let after_clear_user = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert_eq!(after_clear_user.camera_model.as_deref(), Some("A"));
    assert_eq!(after_clear_user.lens_model, None);
    assert!(after_clear_user.legacy_protected);

    // 4. Only after explicit clear_legacy_protection do values switch to "B" / "Lens B".
    db.clear_legacy_protection(a.id).unwrap();
    let after_clear_legacy = db.resolve_asset_by_id(a.id).unwrap().unwrap().asset;
    assert!(!after_clear_legacy.legacy_protected);
    assert_eq!(after_clear_legacy.camera_model.as_deref(), Some("B"));
    assert_eq!(after_clear_legacy.lens_model.as_deref(), Some("Lens B"));
}

#[test]
fn review_item3_membership_changes_report_offset_conflicts_without_extra_recompute() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1");
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();

    // Seed metadata on unassigned contents FIRST (offsets +540 and 0 on same second).
    let c1 = seed_content_only(&db, "off1111", "raw", "cr3");
    let c2 = seed_content_only(&db, "off2222", "image", "jpg");
    let c3 = seed_content_only(&db, "off3333", "image", "jpg");
    for (cid, off) in [(c1, 540), (c2, 0), (c3, -300)] {
        assert!(db
            .upsert_content_metadata(
                cid,
                &ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    captured_offset_minutes: Some(off),
                    ..Default::default()
                },
            )
            .unwrap()
            .is_none());
    }

    // 1. assign_content_to_asset: 1st has no conflict, 2nd reports conflict directly (no extra recompute!).
    let r1 = db.assign_content_to_asset(c1, a1.id).unwrap();
    assert!(r1.offset_conflicts.is_empty());
    let r2 = db.assign_content_to_asset(c2, a1.id).unwrap();
    assert_eq!(
        r2.offset_conflicts,
        vec![OffsetConflict {
            asset_id: a1.id,
            conflicting_offsets: vec![(c1, 540), (c2, 0)],
        }]
    );
    let gen_after_r2 = r2.new_catalog_generation;
    assert_eq!(db.catalog_generation().unwrap(), gen_after_r2);

    // 2. bind_file_to_asset on an undetermined file of c3 -> a1 directly reports 3-way conflict!
    let f3 = seed_file_with_role(&db, sk, "IMG_3.JPG", c3, None, "original");
    let bind_conflict = db.bind_file_to_asset(f3, a1.id).unwrap();
    assert_eq!(
        bind_conflict,
        Some(OffsetConflict {
            asset_id: a1.id,
            conflicting_offsets: vec![(c1, 540), (c2, 0), (c3, -300)],
        })
    );

    // 3. unlink_content_all_copies(c3) still reports remaining 2-way conflict on a1!
    let unlinked = db.unlink_content_all_copies(c3).unwrap();
    assert_eq!(
        unlinked.offset_conflicts,
        vec![OffsetConflict {
            asset_id: a1.id,
            conflicting_offsets: vec![(c1, 540), (c2, 0)],
        }]
    );

    // 4. Moving c2 -> a2 resolves a1's conflict; merging a1 -> a2 directly reports the conflict on a2!
    let moved = db.assign_content_to_asset(c2, a2.id).unwrap();
    assert!(moved.offset_conflicts.is_empty());
    let merged = db.merge_assets(a1.id, a2.id).unwrap();
    assert_eq!(
        merged.offset_conflicts,
        vec![OffsetConflict {
            asset_id: a2.id,
            conflicting_offsets: vec![(c1, 540), (c2, 0)],
        }]
    );
}
