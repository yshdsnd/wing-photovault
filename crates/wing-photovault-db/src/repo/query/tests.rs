use rusqlite::params;

use crate::model::{
    FindCursor, FindFilter, StatsFilter, StatsReport, StatusReport, StorageCoverageReport,
};
use crate::repo::assets::CreateAssetInput;
use crate::repo::metadata::{MetadataField, MetadataValue};
use crate::Database;
use wing_photovault_core::model::ExtractedMetadata;

fn seed_storage(
    db: &Database,
    id: &str,
    tier: &str,
    priority: i32,
    failure_domain: Option<&str>,
) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO storage_config (
                    id, media_type, tier, created_at, updated_at, priority, failure_domain, retired
                 ) VALUES (?1, 'ssd', ?2, 1000, 1000, ?3, ?4, 0)",
            params![id, tier, priority, failure_domain],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

#[test]
fn status_and_stats_keep_storage_id_order_even_with_an_old_cache() {
    let db = Database::open_in_memory().unwrap();
    seed_storage(&db, "z", "hot", 100, None);
    seed_storage(&db, "a", "warm", 1, None);
    let mut status = db.status().unwrap();
    let mut stats = db.stats().unwrap();
    assert_eq!(status.storages[0].storage_id, "a");
    assert_eq!(stats.by_storage[0].storage_id, "a");
    status.storages.reverse();
    stats.by_storage.reverse();
    let gen = db.catalog_generation().unwrap();
    assert!(db.write_summary_cache("status", gen, &status).unwrap());
    assert!(db.write_summary_cache("stats:default", gen, &stats).unwrap());
    assert_eq!(db.status().unwrap().storages[0].storage_id, "a");
    assert_eq!(db.stats().unwrap().by_storage[0].storage_id, "a");
}

#[test]
fn equipment_reports_keep_top_thirty_after_grouping() {
    let db = Database::open_in_memory().unwrap();
    db.conn().execute_batch(
        "WITH RECURSIVE series(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM series WHERE n<35)
             INSERT INTO assets(public_id,camera_model,lens_model,created_at,updated_at)
             SELECT printf('id%02d',n),printf('camera%02d',n),printf('lens%02d',n),1,1 FROM series"
    ).unwrap();
    for split_extenders in [false, true] {
        let filter = StatsFilter { split_extenders, ..Default::default() };
        let stats = db.stats_filtered(&filter).unwrap();
        assert_eq!(stats.by_camera.len(), 30);
        assert_eq!(stats.by_lens.len(), 30);
        assert_eq!(stats.by_camera[0].label, "camera35");
        assert_eq!(stats.by_lens[0].label, if split_extenders { "lens01" } else { "lens35" });
    }
}

fn seed_content_and_file(
    db: &Database,
    sk: i64,
    hash_hex: &str,
    rel_path: &str,
    asset_id: i64,
    format: &str,
    byte_size: i64,
) -> (i64, i64) {
    db.conn()
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, ?2, 'image', ?3, 1000)",
            params![hash_hex, byte_size, format],
        )
        .unwrap();
    let cid = db.conn().last_insert_rowid();
    db.assign_content_to_asset(cid, asset_id).unwrap();
    db.conn()
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', ?3, 1000, ?4, ?5, 'original', 'present', 1000, 1000)",
            params![sk, rel_path, byte_size, cid, asset_id],
        )
        .unwrap();
    (cid, db.conn().last_insert_rowid())
}

#[test]
fn b10_5_six_find_conditions_keyset_cursors_standard_3_summaries_and_100_pin_updates() {
    let db = Database::open_in_memory().unwrap();
    let sk_hot = seed_storage(&db, "hot_1", "hot", 100, Some("local-pc"));
    let sk_bak1 = seed_storage(&db, "bak_1", "backup", 10, Some("nas-a"));
    let sk_bak2 = seed_storage(&db, "bak_2", "backup", 5, Some("usb-b"));

    // Seed 120 Assets with varied dates, cameras/lenses, ISO, and backups.
    let mut asset_ids = Vec::with_capacity(120);
    for i in 0..120i64 {
        let day = 1 + (i % 28);
        let hour = (i / 28) % 24;
        let captured = format!("2026-06-{day:02}T{hour:02}:{:02}:00", i % 60);
        let cam = if i % 2 == 0 {
            "Canon EOS R5"
        } else {
            "Nikon Z8"
        };
        let lens = if i % 2 == 0 {
            "RF24-70mm F2.8 L"
        } else {
            "NIKKOR Z 24-70mm"
        };
        let iso = if i % 3 == 0 { 1600 } else { 200 };
        let a = db.create_asset(&CreateAssetInput::default()).unwrap();
        asset_ids.push(a.id);

        let (cid, _) = seed_content_and_file(
            &db,
            sk_hot,
            &format!("h{i:06}"),
            &format!("2026/{i:04}.jpg"),
            a.id,
            "jpg",
            1000 + i,
        );
        db.upsert_content_metadata(
            cid,
            &ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(captured),
                camera_model: Some(cam.into()),
                lens_model: Some(lens.into()),
                iso: Some(iso),
                ..Default::default()
            },
        )
        .unwrap();
        // Back up even items to bak_1, and multiples of 4 also to bak_2 (2+ domains).
        if i % 2 == 0 {
            db.conn()
                .execute(
                    "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                            content_id, asset_id, role, presence, created_at, updated_at
                         ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', ?3, 1000, ?4, ?5, 'backup', 'present', 1000, 1000)",
                    params![sk_bak1, format!("2026/{i:04}.jpg"), 1000 + i, cid, a.id],
                )
                .unwrap();
        }
        if i % 4 == 0 {
            db.conn()
                .execute(
                    "INSERT INTO files (
                            storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                            content_id, asset_id, role, presence, created_at, updated_at
                         ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', ?3, 1000, ?4, ?5, 'backup', 'present', 1000, 1000)",
                    params![sk_bak2, format!("2026/{i:04}.jpg"), 1000 + i, cid, a.id],
                )
                .unwrap();
        }
    }

    // B10-5 Condition 1 & 2: first page (limit 50) + next cursor page — no overlap, exact order.
    let p1 = db
        .find_page(&FindFilter {
            limit: Some(50),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(p1.items.len(), 50);
    assert!(p1.has_more);
    assert!(p1.items.iter().all(|r| r.storage_id == "hot_1" || r.storage_id == "bak_1" || r.storage_id == "bak_2"));
    let next_cur = FindCursor::decode(p1.next_cursor.as_deref().unwrap()).unwrap();
    let p2 = db
        .find_page(&FindFilter {
            limit: Some(50),
            cursor: Some(next_cur),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(p2.items.len(), 50);
    assert!(p2.has_more);
    // Verify strict ordering across page boundary.
    let last_p1 = p1.items.last().unwrap();
    let first_p2 = p2.items.first().unwrap();
    assert!(
        (last_p1.captured_at.as_deref().unwrap_or("") > first_p2.captured_at.as_deref().unwrap_or(""))
            || (last_p1.captured_at == first_p2.captured_at && last_p1.file_id < first_p2.file_id)
    );

    // B10-5 Condition 3: camera + lens filter.
    let gear_page = db
        .find_page(&FindFilter {
            camera: Some("Canon EOS R5".into()),
            lens: Some("RF24-70mm".into()),
            limit: Some(50),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(gear_page.items.len(), 50);
    assert!(gear_page
        .items
        .iter()
        .all(|r| r.camera_model.as_deref() == Some("Canon EOS R5")));

    // B10-5 Condition 4: deep cursor jump.
    let deep_page = db
        .find_page(&FindFilter {
            cursor: Some(FindCursor {
                captured_at: "2026-06-10T00:00:00".into(),
                file_id: 0,
            }),
            limit: Some(50),
            ..Default::default()
        })
        .unwrap();
    assert!(!deep_page.items.is_empty());
    assert!(deep_page
        .items
        .iter()
        .all(|r| r.captured_at.as_deref().unwrap_or("") <= "2026-06-10T00:00:00"));

    // B10-5 Condition 5: min_iso >= 800.
    let iso_page = db
        .find_page(&FindFilter {
            min_iso: Some(800),
            limit: Some(50),
            ..Default::default()
        })
        .unwrap();
    assert!(!iso_page.items.is_empty());
    assert!(iso_page.items.iter().all(|r| r.iso.unwrap_or(0) >= 800));

    // B10-5 Condition 6: storage_id resolved via storage_config.id -> storage_key.
    let st_page = db
        .find_page(&FindFilter {
            storage_id: Some("bak_2".into()),
            limit: Some(50),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(st_page.items.len(), 30);
    assert!(st_page.items.iter().all(|r| r.storage_id == "bak_2"));

    // Standard 3 summaries + cache verification (NO temp triggers; computed_at MUST be SQLite INTEGER).
    let (st_rep, cov_rep, stats_rep) = db.refresh_standard_summaries().unwrap();
    assert_eq!(st_rep.schema_version, 11);
    assert_eq!(st_rep.total_assets, 120);
    assert_eq!(st_rep.total_contents, 120);
    assert_eq!(st_rep.total_present_files, 120 + 60 + 30);
    assert_eq!(cov_rep.backed_up_contents, 60);
    assert_eq!(cov_rep.backed_up_2plus_contents, 30);
    assert_eq!(cov_rep.unbacked_contents, 60);
    assert_eq!(stats_rep.backed_up_contents, 60);
    assert_eq!(stats_rep.backed_up_2plus_domains, 30);

    // Cached reads match refreshed reports identically.
    assert_eq!(
        serde_json::to_value(db.status().unwrap()).unwrap(),
        serde_json::to_value(&st_rep).unwrap()
    );
    assert_eq!(
        serde_json::to_value(db.storage_coverage_matrix().unwrap()).unwrap(),
        serde_json::to_value(&cov_rep).unwrap()
    );
    assert_eq!(
        serde_json::to_value(db.stats().unwrap()).unwrap(),
        serde_json::to_value(&stats_rep).unwrap()
    );

    // Verify summary_cache.computed_at is strictly SQLite INTEGER (no temp triggers needed).
    let non_int_cache: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM summary_cache WHERE typeof(computed_at) <> 'integer'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(non_int_cache, 0);

    // B10-5 fixed 100-asset hot_pinned update (direct i64 updated_at, no temp triggers).
    let first_100 = &asset_ids[..100];
    let updated = db.set_asset_hot_pinned(first_100, true).unwrap();
    assert_eq!(updated, 100);
    let pinned_sum: i64 = db
        .conn()
        .query_row(
            "SELECT SUM(hot_pinned) FROM (SELECT hot_pinned FROM assets ORDER BY id LIMIT 100)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pinned_sum, 100);
    let non_int_updated: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM (SELECT updated_at FROM assets ORDER BY id LIMIT 100) WHERE typeof(updated_at) <> 'integer'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(non_int_updated, 0);

    // Cache was automatically invalidated by set_asset_hot_pinned's catalog_generation bump!
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
}

#[test]
fn cache_invalidates_on_override_and_membership_change_and_host_observation_is_explicit() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1", "hot", 100, Some("pc-1"));
    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let (c1, _) = seed_content_and_file(&db, sk, "inv1111", "2026/inv.jpg", a1.id, "jpg", 500);

    db.refresh_standard_summaries().unwrap();
    assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_some());

    // 1. Metadata override invalidates summary_cache and updates stats camera bucket.
    db.set_user_override(
        a1.id,
        MetadataField::CameraModel,
        &MetadataValue::Text(Some("Leica M11".into())),
    )
    .unwrap();
    assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_none());
    let stats_after_override = db.stats().unwrap();
    assert!(stats_after_override
        .by_camera
        .iter()
        .any(|b| b.label == "Leica M11" && b.count == 1));

    // 2. Refresh cache again, then move content c1 -> a2: cache invalidates!
    db.refresh_standard_summaries().unwrap();
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
    db.assign_content_to_asset(c1, a2.id).unwrap();
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());

    // 3. Rating / pick_status / favorite validation & invalidation.
    db.refresh_standard_summaries().unwrap();
    assert!(db.set_asset_rating(a1.id, 6).is_err());
    assert!(db.set_asset_pick_status(a1.id, "starred").is_err());
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
    db.set_asset_rating(a1.id, 5).unwrap();
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
    db.set_asset_pick_status(a1.id, "picked").unwrap();
    db.set_asset_favorite(a1.id, true).unwrap();

    // 4. Intentional host-scoped observation status: unobserved by default,
    //    never falling back to legacy_location.root_path, and live mount_probe updates
    //    reflect immediately even when summary_cache is warm.
    db.refresh_standard_summaries().unwrap();
    let db = db.with_host("host-a");
    let status_unobs = db.status().unwrap();
    assert_eq!(status_unobs.storages[0].status, "unobserved");
    assert_eq!(status_unobs.storages[0].root_path, "");
    assert_eq!(status_unobs.storages[0].last_seen_at, None);

    db.conn()
        .execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
                 VALUES ('host-a', 'Workstation', 'windows', 1000, 1000)",
            [],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
                 VALUES (?1, 'host-a', 'D:/Photos', 1000, 1000)",
            params![sk],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO mount_probe (storage_key, host_id, probe_id, checked_at, state)
                 VALUES (?1, 'host-a', 'p1', 1700000000000000000, 'online')",
            params![sk],
        )
        .unwrap();
    // Warm cache still hits while reporting host-a's live observation!
    let db = db.with_host("host-a");
    let status_host_a = db.status().unwrap();
    assert_eq!(status_host_a.storages[0].status, "online");
    assert_eq!(status_host_a.storages[0].root_path, "D:/Photos");
    assert!(status_host_a.storages[0].last_seen_at.is_some());
    let db = db.with_host("host-b");
    let status_host_b = db.status().unwrap();
    assert_eq!(status_host_b.storages[0].status, "unobserved");
    assert_eq!(status_host_b.storages[0].root_path, "");
}

#[test]
fn review_p1_added_since_and_updated_since_keyset_pagination_matches_unbounded_with_equal_timestamps() {
    let db = Database::open_in_memory().unwrap();
    let sk = seed_storage(&db, "hot_1", "hot", 100, Some("pc-1"));

    // 3 files with NULL captured_at and identical created_at/updated_at = 1000 ns,
    // plus 2 more files with newer timestamps to test mixed + tied ordering.
    for (i, (created_ns, updated_ns)) in [
        (1000i64, 1000i64),
        (1000, 1000),
        (1000, 1000),
        (2500, 1500),
        (2500, 3000),
    ]
    .into_iter()
    .enumerate()
    {
        let a = db.create_asset(&CreateAssetInput::default()).unwrap();
        db.conn()
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                     VALUES ('blake3', ?1, 100, 'image', 'jpg', 1000)",
                params![format!("ts{i:04}")],
            )
            .unwrap();
        let cid = db.conn().last_insert_rowid();
        db.assign_content_to_asset(cid, a.id).unwrap();
        db.conn()
            .execute(
                "INSERT INTO files (
                        storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                        content_id, asset_id, role, presence, created_at, updated_at
                     ) VALUES (?1, ?2, 'f.jpg', 'f', '.jpg', 100, 1000, ?3, ?4, 'original', 'present', ?5, ?6)",
                params![sk, format!("2026/f{i}.jpg"), cid, a.id, created_ns, updated_ns],
            )
            .unwrap();
    }

    // Test BOTH added_since and updated_since with limit = 1: concatenated pages MUST equal unbounded find!
    for filter_base in [
        FindFilter {
            added_since: Some("1970-01-01T00:00:00Z".into()),
            ..Default::default()
        },
        FindFilter {
            updated_since: Some("1970-01-01T00:00:00Z".into()),
            ..Default::default()
        },
    ] {
        let expected_ids: Vec<i64> = db
            .find(&filter_base)
            .unwrap()
            .into_iter()
            .map(|r| r.file_id)
            .collect();
        assert_eq!(expected_ids.len(), 5);

        let mut paged_ids = Vec::new();
        let mut cursor: Option<FindCursor> = None;
        loop {
            let page = db
                .find_page(&FindFilter {
                    limit: Some(1),
                    cursor: cursor.clone(),
                    ..filter_base.clone()
                })
                .unwrap();
            paged_ids.extend(page.items.iter().map(|r| r.file_id));
            if !page.has_more {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = Some(FindCursor::decode(page.next_cursor.as_deref().unwrap()).unwrap());
            assert!(paged_ids.len() <= 5, "pagination loop exceeded total rows");
        }
        assert_eq!(paged_ids, expected_ids);
    }
}

#[test]
fn review_p2_storage_config_add_and_tier_change_invalidate_standard_summary_cache() {
    use std::path::PathBuf;
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    let db = Database::open_in_memory().unwrap();
    let cfg_a = StorageConfig {
        id: "hot_a".into(),
        root: PathBuf::from("C:/Photos/A"),
        media: MediaType::Ssd,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        volume_id: None,
        failure_domain: Some("pc".into()),
        backup_domain: None,
        priority: Some(100),
        min_free_gb: None,
        io_workers: None,
        io_group: None,
        exclude_paths: Vec::new(),
        remote_scan: None,
        sealed: false,
    };
    let sk_a = db.upsert_storage_config(&cfg_a, false).unwrap();
    let a = db.create_asset(&CreateAssetInput::default()).unwrap();
    seed_content_and_file(&db, sk_a, "p2hash1", "2026/a.jpg", a.id, "jpg", 500);

    // Warm all 3 standard summaries.
    db.refresh_standard_summaries().unwrap();
    assert_eq!(db.status().unwrap().storages.len(), 1);
    assert_eq!(db.storage_coverage_matrix().unwrap().storages.len(), 1);
    assert_eq!(db.stats().unwrap().by_storage.len(), 1);

    // 1. Adding storage B via upsert_storage_config MUST invalidate summary_cache!
    let mut cfg_b = cfg_a.clone();
    cfg_b.id = "hot_b".into();
    cfg_b.root = PathBuf::from("C:/Photos/B");
    db.upsert_storage_config(&cfg_b, false).unwrap();
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
    assert_eq!(db.status().unwrap().storages.len(), 2);
    assert_eq!(db.storage_coverage_matrix().unwrap().storages.len(), 2);
    assert_eq!(db.stats().unwrap().by_storage.len(), 2);

    // 2. Warm again, then change B's tier to Backup via upsert_storage_config:
    //    all 3 summaries MUST invalidate and match fresh recomputation!
    db.refresh_standard_summaries().unwrap();
    cfg_b.tier = StorageTier::Backup;
    cfg_b.backup_mode = BackupMode::Managed;
    cfg_b.failure_domain = Some("nas".into());
    db.upsert_storage_config(&cfg_b, false).unwrap();
    assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());

    let (st_now, cov_now, stats_now) = (
        db.status().unwrap(),
        db.storage_coverage_matrix().unwrap(),
        db.stats().unwrap(),
    );
    let refreshed = db.refresh_standard_summaries().unwrap();
    assert_eq!(
        serde_json::to_value((&st_now, &cov_now, &stats_now)).unwrap(),
        serde_json::to_value(&refreshed).unwrap()
    );
    assert!(cov_now
        .storages
        .iter()
        .any(|s| s.storage_id == "hot_b" && s.is_backup));
}


#[test]
fn curation_updates_bump_generation_invalidate_cache_and_reject_invalid_inputs() {
    let db = Database::open_in_memory().unwrap();
    let sk_hot = seed_storage(&db, "hot", "hot", 10, Some("pc"));
    let sk_bak = seed_storage(&db, "bak", "backup", 1, Some("nas"));

    let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
    let (c1, _) = seed_content_and_file(&db, sk_hot, "h1", "2025/a.jpg", a1.id, "JPEG", 1200);
    db.conn()
        .execute(
            "INSERT INTO files (
                storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                content_id, asset_id, role, presence, created_at, updated_at
             ) VALUES (?1, '2025/a.jpg', 'a.jpg', 'a', 'jpg', 1200, 1000, ?2, ?3, 'backup', 'present', 1000, 1000)",
            params![sk_bak, c1, a1.id],
        )
        .unwrap();

    // Cached standard summaries match uncached calculations
    let (st_cached, cov_cached, stats_cached) = db.refresh_standard_summaries().unwrap();
    let st_uncached = db.status_uncached().unwrap();
    let cov_uncached = db.storage_coverage_matrix_uncached().unwrap();
    let stats_uncached = db.stats_filtered_uncached(&StatsFilter::default()).unwrap();
    assert_eq!(
        serde_json::to_value(&st_cached).unwrap(),
        serde_json::to_value(&st_uncached).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&cov_cached).unwrap(),
        serde_json::to_value(&cov_uncached).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&stats_cached).unwrap(),
        serde_json::to_value(&stats_uncached).unwrap()
    );

    let gen0 = db.catalog_generation().unwrap();
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());

    // Empty hot_pinned batch is a no-op and keeps generation + cache intact
    assert_eq!(db.set_asset_hot_pinned(&[], true).unwrap(), 0);
    assert_eq!(db.catalog_generation().unwrap(), gen0);
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());

    // Invalid inputs and unknown asset IDs are rejected without bumping generation
    assert!(db.set_asset_rating(a1.id, -1).is_err());
    assert!(db.set_asset_rating(a1.id, 6).is_err());
    assert!(db.set_asset_rating(999_999, 5).is_err());
    assert!(db.set_asset_pick_status(a1.id, "invalid").is_err());
    assert!(db.set_asset_pick_status(999_999, "picked").is_err());
    assert!(db.set_asset_favorite(999_999, true).is_err());
    assert_eq!(db.catalog_generation().unwrap(), gen0);

    // Rating update bumps generation, invalidates cache, and blocks stale-generation writes
    db.set_asset_rating(a1.id, 5).unwrap();
    let gen1 = db.catalog_generation().unwrap();
    assert!(gen1 > gen0);
    assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
    assert!(!db.write_summary_cache("status", gen0, &st_cached).unwrap());

    // Pick status and favorite updates each bump generation
    db.set_asset_pick_status(a1.id, "picked").unwrap();
    let gen2 = db.catalog_generation().unwrap();
    assert!(gen2 > gen1);

    db.set_asset_favorite(a1.id, true).unwrap();
    let gen3 = db.catalog_generation().unwrap();
    assert!(gen3 > gen2);

    // Hot pinned update bumps generation and persists all curation columns
    assert_eq!(db.set_asset_hot_pinned(&[a1.id], true).unwrap(), 1);
    assert!(db.catalog_generation().unwrap() > gen3);
    let (rating, pick, fav, pinned): (i64, String, i64, i64) = db
        .conn()
        .query_row(
            "SELECT rating, pick_status, is_favorite, hot_pinned FROM assets WHERE id = ?1",
            params![a1.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((rating, pick.as_str(), fav, pinned), (5, "picked", 1, 1));
}
