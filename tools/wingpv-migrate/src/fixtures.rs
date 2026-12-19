//! Reusable synthetic v10 test fixture builders for D11a, D9, D10b, and D11b.
//!
//! Uses only `crate::v10::CANONICAL_V10_SCHEMA_SQL` (never `wing_photovault_db::migrations`)
//! so migration tests remain completely decoupled from legacy v10 product code.

use std::path::Path;

use rusqlite::{params, Connection};

use crate::v10::{CANONICAL_V10_MIGRATIONS, CANONICAL_V10_SCHEMA_SQL};

/// Create a closed, standalone canonical v10 SQLite database at `path` with
/// `schema_migrations` 1..=10 and default `catalog_meta`.
pub fn create_empty_canonical_v10(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    conn.execute_batch(CANONICAL_V10_SCHEMA_SQL)?;
    for (ver, name) in CANONICAL_V10_MIGRATIONS {
        conn.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
            params![ver, name, "2026-01-01T00:00:00+00:00"],
        )?;
    }
    conn.execute(
        "INSERT INTO catalog_meta (key, value, updated_at) VALUES ('catalog_generation', '7', '2026-01-01 00:00:00')",
        [],
    )?;
    Ok(conn)
}

/// Populate a canonical v10 database with a minimal boundary-rich dataset covering
/// D2, D3a, D3b, D4, D5, D6, D7, D8, and D10a conversion rules.
pub fn populate_boundary_v10(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        -- Storages: test BINARY ordering ('A_ssd' < 'b_nas' < 'z_retired'), retired flag, NULL vs Some fields, ns timestamp
        INSERT INTO storages (id, root_path, media_type, tier, volume_id, last_seen_at, created_at, updated_at, access_mode, backup_mode, status, failure_domain, priority, backup_domain) VALUES
            ('b_nas', '/mnt/nas', 'nas', 'cold', NULL, NULL, '2025-01-02T03:04:05.000000001+00:00', '2025-01-02T03:04:05+00:00', 'managed', 'mirror', 'online', 'nas-rack', 20, 'nas-group'),
            ('A_ssd', 'D:/Photos', 'ssd', 'hot', 'VOL-SSD-1', '2025-06-15T12:34:56.123456789+00:00', '2025-01-01T00:00:00+00:00', '2025-01-01T00:00:00+00:00', 'managed', 'none', 'online', 'pc-local', 10, NULL),
            ('z_retired', 'E:/Old', 'hdd', 'cold', 'VOL-OLD', '2024-12-31T23:59:59+00:00', '2024-01-01T00:00:00+00:00', '2024-12-31T23:59:59+00:00', 'read_only', 'external', 'retired', NULL, 0, NULL);

        INSERT INTO hosts (id, name, os, created_at, updated_at) VALUES
            ('host-win', 'MainPC', 'windows', '2025-01-01T00:00:00+00:00', '2025-01-01T00:00:00+00:00');

        INSERT INTO storage_mounts (storage_id, host_id, root_path, created_at, updated_at) VALUES
            ('A_ssd', 'host-win', 'D:/Photos', '2025-01-01T00:00:00+00:00', '2025-01-01T00:00:00+00:00'),
            ('b_nas', 'host-win', '//nas/photos', '2025-01-02T00:00:00+00:00', '2025-01-02T00:00:00+00:00');

        -- Contents: RAW+JPEG pair (1,2), explicit UTC+00:00 (3), 1-sec diff negative offset (4), minimal NULL/0 (5)
        INSERT INTO contents (id, hash_algo, hash_hex, byte_size, partial_hash, media_kind, format, created_at) VALUES
            (10, 'blake3', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 30000000, 'part10', 'photo', 'cr3', '2025-02-01T00:00:00+00:00'),
            (11, 'blake3', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 5000000, NULL, 'photo', 'jpeg', '2025-02-01T00:00:00+00:00'),
            (12, 'blake3', 'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', 12000000, NULL, 'photo', 'cr3', '2025-02-02T00:00:00+00:00'),
            (13, 'blake3', 'dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd', 8000000, NULL, 'photo', 'jpeg', '2025-02-03T00:00:00+00:00'),
            (14, 'blake3', 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee', 1024, NULL, 'photo', 'jpeg', '2025-02-04T00:00:00+00:00');

        -- Assets
        INSERT INTO assets (id, captured_at, captured_subsec, camera_make, camera_model, camera_serial, lens_model, rating, pick_status, is_favorite, hot_pinned, created_at, updated_at, public_id) VALUES
            -- Asset 100: matches RAW content 10 (+09:00)
            (100, '2025-03-01T10:20:30', '45', 'Canon', 'EOS R5', 'SER-100', 'RF 50mm F1.2L', 5, 'picked', 1, 1, '2025-03-01T01:20:30+00:00', '2025-03-01T01:20:30+00:00', 'pub-asset-100'),
            -- Asset 101: explicit UTC (+00:00), manual lens_model override, explicit NULL camera_serial vs non-NULL in content_metadata
            (101, '2025-03-02T00:00:00', NULL, 'Canon', 'EOS R6', NULL, 'Manual Lens Override', 3, 'unreviewed', 0, 0, '2025-03-02T00:00:00+00:00', '2025-03-02T00:00:00+00:00', 'pub-asset-101'),
            -- Asset 102: 1-second diff vs content 13 (B10-3 Asset 143840 pattern) -> keep v10 captured_at, offset NULL, legacy capture override
            (102, '2004-11-12T21:14:34', NULL, 'Nikon', 'D70', NULL, NULL, 1, 'rejected', 0, 0, '2025-03-03T00:00:00+00:00', '2025-03-03T00:00:00+00:00', 'pub-asset-102'),
            -- Asset 103: NULL captured_at, 0 rating/favorite/hot_pinned
            (103, NULL, NULL, NULL, NULL, NULL, NULL, 0, 'unreviewed', 0, 0, '2025-03-04T00:00:00+00:00', '2025-03-04T00:00:00+00:00', 'pub-asset-103');

        INSERT INTO content_metadata (content_id, extractor, captured_at, captured_subsec, camera_make, camera_model, camera_serial, lens_model, raw_json, extracted_at) VALUES
            (10, 'cr3', '2025-03-01T10:20:30', '45', 'Canon', 'EOS R5', 'SER-100', 'RF 50mm F1.2L', '{"DateTimeOriginal":"2025:03:01 10:20:30","SubSecTimeOriginal":"45","OffsetTimeOriginal":"+09:00"}', '2025-03-01T01:21:00+00:00'),
            (11, 'native', '2025-03-01T10:20:30', NULL, 'Canon', 'EOS R5', NULL, 'RF 50mm F1.2L', '{"DateTimeOriginal":"2025:03:01 10:20:30"}', '2025-03-01T01:21:00+00:00'),
            (12, 'cr3', '2025-03-02T00:00:00', NULL, 'Canon', 'EOS R6', 'SN-999', 'RF 24-70mm F2.8L', '{"DateTimeOriginal":"2025:03:02 00:00:00","OffsetTimeOriginal":"+00:00"}', '2025-03-02T00:01:00+00:00'),
            (13, 'native', '2004-11-12T21:14:35', NULL, 'Nikon', 'D70', NULL, NULL, '{"DateTimeOriginal":"2004:11:12 21:14:35","OffsetTimeOriginal":"-05:00"}', '2025-03-03T00:01:00+00:00');

        INSERT INTO scan_runs (id, storage_id, started_at, finished_at, mode, status, files_scanned) VALUES
            (20, 'A_ssd', '2025-03-01T01:00:00+00:00', '2025-03-01T01:05:00+00:00', 'full', 'completed', 5),
            (21, NULL, '2025-03-02T01:00:00+00:00', NULL, 'incremental', 'running', 0);

        INSERT INTO files (id, storage_id, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, ctime_ns, content_id, asset_id, role, presence, last_seen_scan_id, created_at, updated_at, last_seen_at, last_verified_at) VALUES
            (30, 'A_ssd', '2025/IMG_0001.CR3', 'IMG_0001.CR3', 'IMG_0001', 'cr3', 30000000, 1740824430000000000, NULL, 10, 100, 'original', 'present', 20, '2025-03-01T01:20:30+00:00', '2025-03-01T01:20:30+00:00', '2025-03-01T01:20:30+00:00', '2025-06-15T12:34:56.123456789+00:00'),
            -- Second copy of content 10 with NULL asset_id: MUST stay NULL (never guessed from file 30)
            (31, 'b_nas', '2025/IMG_0001.CR3', 'IMG_0001.CR3', 'IMG_0001', 'cr3', 30000000, 1740824430000000000, 1740824430000000000, 10, NULL, 'original', 'present', 20, '2025-03-01T01:20:30+00:00', '2025-03-01T01:20:30+00:00', NULL, NULL),
            (32, 'A_ssd', '2025/IMG_0001.JPG', 'IMG_0001.JPG', 'IMG_0001', 'jpg', 5000000, 1740824430000000000, NULL, 11, 100, 'original', 'present', 20, '2025-03-01T01:20:30+00:00', '2025-03-01T01:20:30+00:00', NULL, NULL),
            (33, 'A_ssd', '2025/IMG_0002.CR3', 'IMG_0002.CR3', 'IMG_0002', 'cr3', 12000000, 1740873600000000000, NULL, 12, 101, 'original', 'present', 20, '2025-03-02T00:00:00+00:00', '2025-03-02T00:00:00+00:00', NULL, NULL),
            (34, 'A_ssd', '2004/DSC_0001.JPG', 'DSC_0001.JPG', 'DSC_0001', 'jpg', 8000000, 1100294074000000000, NULL, 13, 102, 'original', 'present', 20, '2025-03-03T00:00:00+00:00', '2025-03-03T00:00:00+00:00', NULL, NULL),
            (35, 'b_nas', 'misc/empty_exif.jpg', 'empty_exif.jpg', 'empty_exif', 'jpg', 1024, 1741046400000000000, NULL, 14, 103, 'original', 'present', 20, '2025-03-04T00:00:00+00:00', '2025-03-04T00:00:00+00:00', NULL, NULL);

        INSERT INTO operation_journal (id, op_group_id, op_type, state, host_id, asset_id, file_id, src_storage_id, src_rel_path, dst_storage_id, dst_rel_path, expected_algo, expected_hash, actual_hash, byte_size, error_message, created_at, updated_at) VALUES
            (40, 'grp-1', 'backup', 'committed', 'host-win', 100, 30, 'A_ssd', '2025/IMG_0001.CR3', 'b_nas', '2025/IMG_0001.CR3', 'blake3', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 30000000, NULL, '2025-03-01T02:00:00+00:00', '2025-03-01T02:00:05.500+00:00'),
            (41, 'grp-2', 'verify', 'failed', 'host-win', 101, 33, 'A_ssd', '2025/IMG_0002.CR3', NULL, NULL, 'blake3', 'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', NULL, 12000000, 'simulated read failure', '2025-03-02T02:00:00+00:00', '2025-03-02T02:00:01+00:00');

        INSERT INTO summary_cache (cache_key, generation, payload_json, computed_at) VALUES
            ('status:v1', 7, '{"stale":true}', '2025-03-04T00:00:00+00:00');

        -- High-water marks exceeding max IDs (ensuring deleted IDs are never reused)
        UPDATE sqlite_sequence SET seq = 500 WHERE name = 'assets';
        UPDATE sqlite_sequence SET seq = 999 WHERE name = 'files';
        UPDATE sqlite_sequence SET seq = 777 WHERE name = 'operation_journal';
        "#,
    )?;
    Ok(())
}
