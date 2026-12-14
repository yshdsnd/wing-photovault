use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{DbError, DbResult};

/// Maximum SQLite schema version supported by WING PhotoVault v10.
pub const MAX_SUPPORTED_SCHEMA_VERSION: i64 = 10;

const MIGRATIONS: &[(i64, &str, &str)] = &[
    (1, "v1_initial_schema", V1_INITIAL_SCHEMA),
    (
        2,
        "v2_multihost_permissions_and_verification",
        V2_MULTIHOST_PERMISSIONS_AND_VERIFICATION,
    ),
    (
        3,
        "v3_storage_presence_stem_index",
        V3_STORAGE_PRESENCE_STEM_INDEX,
    ),
    (4, "v4_operation_journal", V4_OPERATION_JOURNAL),
    (5, "v5_quarantine_records", V5_QUARANTINE_RECORDS),
    (6, "v6_storage_priority", V6_STORAGE_PRIORITY),
    (
        7,
        "v7_summary_cache_and_perf_indexes",
        V7_SUMMARY_CACHE_AND_PERF_INDEXES,
    ),
    (
        8,
        "v8_conflict_rel_path_index",
        V8_CONFLICT_REL_PATH_INDEX,
    ),
    (9, "v9_trash_records", V9_TRASH_RECORDS),
    (10, "v10_storage_backup_domain", V10_STORAGE_BACKUP_DOMAIN),
];

const V1_INITIAL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS storages (
    id              TEXT PRIMARY KEY,
    root_path       TEXT NOT NULL,
    media_type      TEXT NOT NULL,
    tier            TEXT NOT NULL,
    volume_id       TEXT,
    last_seen_at    TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS assets (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    captured_at         TEXT,
    captured_subsec     TEXT,
    camera_make         TEXT,
    camera_model        TEXT,
    camera_serial       TEXT,
    lens_model_raw      TEXT,
    lens_model          TEXT,
    focal_length_mm     REAL,
    focal_length_35mm   REAL,
    f_number            REAL,
    shutter_speed_s     REAL,
    shutter_speed_str   TEXT,
    iso                 INTEGER,
    exposure_bias       REAL,
    width               INTEGER,
    height              INTEGER,
    orientation         INTEGER,
    gps_lat             REAL,
    gps_lon             REAL,
    duration_ms         INTEGER,
    fps                 REAL,
    rating              INTEGER NOT NULL DEFAULT 0,
    pick_status         TEXT NOT NULL DEFAULT 'unreviewed',
    is_favorite         INTEGER NOT NULL DEFAULT 0,
    hot_pinned          INTEGER NOT NULL DEFAULT 0,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS contents (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    hash_algo       TEXT NOT NULL,
    hash_hex        TEXT NOT NULL,
    byte_size       INTEGER NOT NULL,
    partial_hash    TEXT,
    media_kind      TEXT NOT NULL,
    format          TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    UNIQUE(hash_algo, hash_hex)
);

CREATE TABLE IF NOT EXISTS content_metadata (
    content_id        INTEGER PRIMARY KEY REFERENCES contents(id) ON DELETE CASCADE,
    extractor         TEXT NOT NULL,
    captured_at       TEXT,
    captured_subsec   TEXT,
    camera_make       TEXT,
    camera_model      TEXT,
    camera_serial     TEXT,
    lens_model_raw    TEXT,
    lens_model        TEXT,
    focal_length_mm   REAL,
    focal_length_35mm REAL,
    f_number          REAL,
    shutter_speed_s   REAL,
    shutter_speed_str TEXT,
    iso               INTEGER,
    exposure_bias     REAL,
    width             INTEGER,
    height            INTEGER,
    orientation       INTEGER,
    gps_lat           REAL,
    gps_lon           REAL,
    duration_ms       INTEGER,
    fps               REAL,
    raw_json          TEXT,
    extracted_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS scan_runs (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_id      TEXT REFERENCES storages(id),
    started_at      TEXT NOT NULL,
    finished_at     TEXT,
    mode            TEXT NOT NULL,
    status          TEXT NOT NULL,
    files_scanned   INTEGER NOT NULL DEFAULT 0,
    files_added     INTEGER NOT NULL DEFAULT 0,
    files_updated   INTEGER NOT NULL DEFAULT 0,
    files_skipped   INTEGER NOT NULL DEFAULT 0,
    files_missing   INTEGER NOT NULL DEFAULT 0,
    bytes_hashed    INTEGER NOT NULL DEFAULT 0,
    error_count     INTEGER NOT NULL DEFAULT 0,
    message         TEXT
);

CREATE TABLE IF NOT EXISTS files (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    storage_id          TEXT NOT NULL REFERENCES storages(id),
    rel_path            TEXT NOT NULL,
    file_name           TEXT NOT NULL,
    file_stem           TEXT NOT NULL,
    ext                 TEXT NOT NULL,
    byte_size           INTEGER NOT NULL,
    mtime_ns            INTEGER NOT NULL,
    ctime_ns            INTEGER,
    content_id          INTEGER REFERENCES contents(id),
    asset_id            INTEGER REFERENCES assets(id),
    role                TEXT NOT NULL DEFAULT 'original',
    presence            TEXT NOT NULL DEFAULT 'present',
    last_seen_scan_id   INTEGER REFERENCES scan_runs(id),
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    UNIQUE(storage_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_files_storage_presence ON files(storage_id, presence);
CREATE INDEX IF NOT EXISTS idx_files_content_id ON files(content_id);
CREATE INDEX IF NOT EXISTS idx_files_asset_id ON files(asset_id);
CREATE INDEX IF NOT EXISTS idx_files_stem_ext ON files(file_stem, ext);
CREATE INDEX IF NOT EXISTS idx_contents_size ON contents(byte_size);
CREATE INDEX IF NOT EXISTS idx_contents_format ON contents(format);
CREATE INDEX IF NOT EXISTS idx_assets_captured_at ON assets(captured_at);
CREATE INDEX IF NOT EXISTS idx_assets_camera_lens ON assets(camera_model, lens_model);
CREATE INDEX IF NOT EXISTS idx_assets_rating_pick ON assets(rating, pick_status);
"#;

const V2_MULTIHOST_PERMISSIONS_AND_VERIFICATION: &str = r#"
CREATE TABLE IF NOT EXISTS hosts (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    os              TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS storage_mounts (
    storage_id      TEXT NOT NULL REFERENCES storages(id) ON DELETE CASCADE,
    host_id         TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    root_path       TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (storage_id, host_id)
);

ALTER TABLE storages ADD COLUMN access_mode TEXT NOT NULL DEFAULT 'managed';
ALTER TABLE storages ADD COLUMN backup_mode TEXT NOT NULL DEFAULT 'none';
ALTER TABLE storages ADD COLUMN status TEXT NOT NULL DEFAULT 'online';
ALTER TABLE storages ADD COLUMN failure_domain TEXT;

ALTER TABLE assets ADD COLUMN public_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_assets_public_id ON assets(public_id);

ALTER TABLE files ADD COLUMN last_seen_at TEXT;
ALTER TABLE files ADD COLUMN last_verified_at TEXT;

-- Separate storage offline state from file-level presence
UPDATE files SET presence = 'present' WHERE presence = 'offline';

CREATE INDEX IF NOT EXISTS idx_assets_captured_id ON assets(captured_at DESC, id ASC);
CREATE INDEX IF NOT EXISTS idx_files_last_verified ON files(storage_id, last_verified_at);
"#;

const V3_STORAGE_PRESENCE_STEM_INDEX: &str = r#"
-- Composite index so in-batch sidecar parent lookup and RAW+JPEG stem lookup
-- use O(log N) B-tree probes instead of scanning all present files in a storage.
CREATE INDEX IF NOT EXISTS idx_files_storage_presence_stem
    ON files(storage_id, presence, file_stem);
"#;

const V4_OPERATION_JOURNAL: &str = r#"
-- Phase 2: Durable state-machine journal for copy/ingest/move/quarantine/restore/verify operations.
CREATE TABLE IF NOT EXISTS operation_journal (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    op_group_id     TEXT NOT NULL,
    op_type         TEXT NOT NULL,
    state           TEXT NOT NULL,
    host_id         TEXT REFERENCES hosts(id),
    asset_id        INTEGER REFERENCES assets(id),
    file_id         INTEGER REFERENCES files(id),
    src_storage_id  TEXT REFERENCES storages(id),
    src_rel_path    TEXT,
    dst_storage_id  TEXT REFERENCES storages(id),
    dst_rel_path    TEXT,
    expected_algo   TEXT,
    expected_hash   TEXT,
    actual_hash     TEXT,
    byte_size       INTEGER,
    error_message   TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_op_journal_group ON operation_journal(op_group_id);
CREATE INDEX IF NOT EXISTS idx_op_journal_state ON operation_journal(state, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_op_journal_type_created ON operation_journal(op_type, created_at DESC);
"#;

const V5_QUARANTINE_RECORDS: &str = r#"
-- Phase 2-3: Safe quarantine metadata enabling lossless restore with preserved Asset ID.
CREATE TABLE IF NOT EXISTS quarantine_records (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id         INTEGER NOT NULL REFERENCES files(id),
    asset_id        INTEGER REFERENCES assets(id),
    content_id      INTEGER NOT NULL REFERENCES contents(id),
    orig_storage_id TEXT NOT NULL REFERENCES storages(id),
    orig_rel_path   TEXT NOT NULL,
    orig_role       TEXT NOT NULL,
    quarantine_path TEXT NOT NULL,
    hash_algo       TEXT NOT NULL,
    hash_hex        TEXT NOT NULL,
    byte_size       INTEGER NOT NULL,
    reason          TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'quarantined', -- 'quarantined' | 'restored'
    quarantined_at  TEXT NOT NULL,
    restored_at     TEXT
);

CREATE INDEX IF NOT EXISTS idx_quarantine_status ON quarantine_records(status, quarantined_at DESC);
CREATE INDEX IF NOT EXISTS idx_quarantine_file_id ON quarantine_records(file_id);
"#;

const V6_STORAGE_PRIORITY: &str = r#"
ALTER TABLE storages ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;
"#;

const V7_SUMMARY_CACHE_AND_PERF_INDEXES: &str = r#"
-- Phase 4-2: Catalog generation counter + materialized/on-demand summary cache
-- so check / status / stats respond in milliseconds on 400k+ file catalogs.
CREATE TABLE IF NOT EXISTS catalog_meta (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

INSERT OR IGNORE INTO catalog_meta (key, value, updated_at)
VALUES ('catalog_generation', '1', datetime('now'));

CREATE TABLE IF NOT EXISTS summary_cache (
    cache_key    TEXT PRIMARY KEY,
    generation   INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    computed_at  TEXT NOT NULL
);

-- Covering index for storage_coverage_matrix and backup-domain aggregation queries.
CREATE INDEX IF NOT EXISTS idx_files_presence_content_storage
    ON files(presence, content_id, storage_id);
"#;

const V8_CONFLICT_REL_PATH_INDEX: &str = r#"
-- Covering index for same-path content conflict detection (`wingpv conflict`).
-- Enables a single linear covering-index scan (`WHERE presence = 'present' GROUP BY rel_path HAVING MIN(content_id) != MAX(content_id)`)
-- without a temp B-tree or self-join over all 400k+ rows.
CREATE INDEX IF NOT EXISTS idx_files_presence_rel_path_storage_content
    ON files(presence, rel_path, storage_id, content_id);
"#;

const V9_TRASH_RECORDS: &str = r#"
-- Phase 4.5: Reversible same-volume trash (`wingpv trash`, replacing direct `delete`).
CREATE TABLE IF NOT EXISTS trash_records (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id         INTEGER REFERENCES files(id) ON DELETE SET NULL,
    asset_id        INTEGER REFERENCES assets(id) ON DELETE SET NULL,
    content_id      INTEGER REFERENCES contents(id) ON DELETE SET NULL,
    orig_storage_id TEXT NOT NULL REFERENCES storages(id),
    orig_rel_path   TEXT NOT NULL,
    orig_role       TEXT NOT NULL,
    trash_path      TEXT NOT NULL,
    hash_algo       TEXT NOT NULL,
    hash_hex        TEXT NOT NULL,
    byte_size       INTEGER NOT NULL,
    reason          TEXT NOT NULL,
    is_last_copy    INTEGER NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'trashed', -- 'trashed' | 'restored' | 'deleted'
    trashed_at      TEXT NOT NULL,
    expires_at      TEXT,
    restored_at     TEXT,
    deleted_at      TEXT
);

CREATE INDEX IF NOT EXISTS idx_trash_status ON trash_records(status, trashed_at DESC);
CREATE INDEX IF NOT EXISTS idx_trash_expires ON trash_records(status, expires_at);
CREATE INDEX IF NOT EXISTS idx_trash_file_id ON trash_records(file_id);
"#;

const V10_STORAGE_BACKUP_DOMAIN: &str = r#"
-- Phase 4.5: Logical backup_domain independent of failure_domain for multi-NAS capacity sharding.
ALTER TABLE storages ADD COLUMN backup_domain TEXT;
"#;

/// Validate that `conn` is either an empty new database (when `allow_empty_new` is true)
/// or a valid WING PhotoVault v1..=v10 database.
///
/// Must be called BEFORE any connection-mutating PRAGMA (e.g. `journal_mode = WAL`) or DDL
/// so that v11, prototype 1001..=1003, or unknown SQLite databases are rejected without
/// modifying any bytes or creating sidecar files.
pub(crate) fn validate_schema_for_v10(conn: &Connection, allow_empty_new: bool) -> DbResult<()> {
    let user_version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    match user_version {
        0 => {}
        1001..=1003 => {
            return Err(DbError::UnsupportedSchema(format!(
                "prototype schema format (user_version={user_version}) is not supported by WING PhotoVault v10"
            )));
        }
        11 => {
            return Err(DbError::UnsupportedSchema(
                "schema v11 (user_version=11) is not supported by WING PhotoVault v10; use the v11 binary with a separate v11 config/DB".to_string(),
            ));
        }
        other => {
            return Err(DbError::UnsupportedSchema(format!(
                "unknown schema user_version={other} (WING PhotoVault v10 requires user_version=0 and schema_migrations version 1..={MAX_SUPPORTED_SCHEMA_VERSION})"
            )));
        }
    }

    let mut user_object_count = 0usize;
    let mut has_schema_migrations = false;
    let mut has_catalog_meta = false;
    {
        let mut stmt = conn.prepare(
            "SELECT type, name FROM sqlite_master
             WHERE type IN ('table', 'view') AND LOWER(name) NOT GLOB 'sqlite_*'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let obj_type: String = row.get(0)?;
            let name: String = row.get(1)?;
            user_object_count += 1;
            if obj_type == "table" && name == "schema_migrations" {
                has_schema_migrations = true;
            }
            if obj_type == "table" && name == "catalog_meta" {
                has_catalog_meta = true;
            }
        }
    }

    if user_object_count == 0 {
        if allow_empty_new {
            return Ok(());
        }
        return Err(DbError::UnsupportedSchema(format!(
            "database is empty or uninitialized (expected schema v1..={MAX_SUPPORTED_SCHEMA_VERSION})"
        )));
    }

    if !has_schema_migrations {
        return Err(DbError::UnsupportedSchema(
            "existing database contains tables/views without v10 schema_migrations table (possible v11 or foreign SQLite database)".to_string(),
        ));
    }

    {
        let mut col_stmt = conn.prepare("PRAGMA table_info(schema_migrations)")?;
        let mut has_version_col = false;
        let mut col_rows = col_stmt.query([])?;
        while let Some(row) = col_rows.next()? {
            let col_name: String = row.get(1)?;
            if col_name == "version" {
                has_version_col = true;
                break;
            }
        }
        if !has_version_col {
            return Err(DbError::UnsupportedSchema(
                "schema_migrations table is missing expected 'version' column".to_string(),
            ));
        }
    }

    {
        let mut ver_stmt = conn.prepare("SELECT typeof(version), version FROM schema_migrations")?;
        let mut ver_rows = ver_stmt.query([])?;
        let mut row_count = 0usize;
        let mut min_v = i64::MAX;
        let mut max_v = i64::MIN;
        while let Some(row) = ver_rows.next()? {
            row_count += 1;
            let ty: String = row.get(0)?;
            if ty != "integer" {
                return Err(DbError::UnsupportedSchema(format!(
                    "schema_migrations contains non-integer version value (type '{ty}')"
                )));
            }
            let v: i64 = row.get(1)?;
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
        if row_count == 0 {
            return Err(DbError::UnsupportedSchema(
                "schema_migrations table is empty; refusing to open unknown or incomplete database"
                    .to_string(),
            ));
        }
        if min_v < 1 {
            return Err(DbError::UnsupportedSchema(format!(
                "schema_migrations contains invalid version {min_v} (expected 1..={MAX_SUPPORTED_SCHEMA_VERSION})"
            )));
        }
        if max_v > MAX_SUPPORTED_SCHEMA_VERSION {
            return Err(DbError::UnsupportedSchema(format!(
                "schema version {max_v} is newer than supported v{MAX_SUPPORTED_SCHEMA_VERSION}"
            )));
        }
    }

    if has_catalog_meta {
        let mut has_key = false;
        let mut has_value = false;
        {
            let mut col_stmt = conn.prepare("PRAGMA table_info(catalog_meta)")?;
            let mut col_rows = col_stmt.query([])?;
            while let Some(row) = col_rows.next()? {
                let col_name: String = row.get(1)?;
                if col_name == "key" {
                    has_key = true;
                } else if col_name == "value" {
                    has_value = true;
                }
            }
        }
        if has_key && has_value {
            let meta_ver: Option<String> = conn
                .query_row(
                    "SELECT value FROM catalog_meta WHERE key = 'schema_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(val) = meta_ver {
                let supported = val
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .is_some_and(|v| (1..=MAX_SUPPORTED_SCHEMA_VERSION).contains(&v));
                if !supported {
                    return Err(DbError::UnsupportedSchema(format!(
                        "catalog_meta schema_version='{val}' is not supported by WING PhotoVault v10"
                    )));
                }
            }
        }
    }

    Ok(())
}

pub fn run_migrations(conn: &mut Connection) -> DbResult<()> {
    validate_schema_for_v10(conn, true)?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version     INTEGER PRIMARY KEY,
            name        TEXT NOT NULL,
            applied_at  TEXT NOT NULL
        );",
    )?;

    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )?;

    for &(version, name, sql) in MIGRATIONS {
        if version > current {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                params![version, name, Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::Database;
    use std::fs;
    use std::path::Path;

    fn has_any_sidecar(path: &Path) -> bool {
        for ext in ["-wal", "-shm", "-journal"] {
            let mut side = path.as_os_str().to_owned();
            side.push(ext);
            if Path::new(&side).exists() {
                return true;
            }
        }
        false
    }

    fn create_standalone_db(path: &Path, wal_mode: bool, setup_sql: &str) {
        let conn = Connection::open(path).unwrap();
        if wal_mode {
            conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        } else {
            conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
        }
        conn.execute_batch(setup_sql).unwrap();
        if wal_mode {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        drop(conn);
        assert!(
            !has_any_sidecar(path),
            "test fixture should be a closed standalone file: {}",
            path.display()
        );
    }

    fn assert_rejected_and_immutable(path: &Path, expected_substr: &str) {
        assert!(!has_any_sidecar(path));
        let bytes_before = fs::read(path).unwrap();

        match Database::open(path) {
            Err(DbError::UnsupportedSchema(msg)) => {
                assert!(
                    msg.contains(expected_substr),
                    "Database::open error '{msg}' did not contain '{expected_substr}'"
                );
            }
            Ok(_) => panic!("Database::open unexpectedly succeeded for {}", path.display()),
            Err(other) => panic!("Database::open returned unexpected error: {other}"),
        }
        assert!(
            !has_any_sidecar(path),
            "Database::open created sidecar file(s) for {}",
            path.display()
        );
        assert_eq!(
            fs::read(path).unwrap(),
            bytes_before,
            "Database::open mutated bytes of {}",
            path.display()
        );

        match Database::open_read_only(path) {
            Err(DbError::UnsupportedSchema(msg)) => {
                assert!(
                    msg.contains(expected_substr),
                    "Database::open_read_only error '{msg}' did not contain '{expected_substr}'"
                );
            }
            Ok(_) => panic!(
                "Database::open_read_only unexpectedly succeeded for {}",
                path.display()
            ),
            Err(other) => panic!("Database::open_read_only returned unexpected error: {other}"),
        }
        assert!(
            !has_any_sidecar(path),
            "Database::open_read_only created sidecar file(s) for {}",
            path.display()
        );
        assert_eq!(
            fs::read(path).unwrap(),
            bytes_before,
            "Database::open_read_only mutated bytes of {}",
            path.display()
        );
    }

    #[test]
    fn v10_new_reopen_and_upgrade_from_v9_succeed() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Brand-new DB initializes to v10 and reopens in RW and RO modes.
        let new_path = dir.path().join("new_v10.db");
        {
            let db = Database::open(&new_path).unwrap();
            assert_eq!(db.status().unwrap().schema_version, MAX_SUPPORTED_SCHEMA_VERSION);
        }
        {
            let db = Database::open(&new_path).unwrap();
            assert_eq!(db.status().unwrap().schema_version, MAX_SUPPORTED_SCHEMA_VERSION);
        }
        {
            let db_ro = Database::open_read_only(&new_path).unwrap();
            assert_eq!(
                db_ro.status().unwrap().schema_version,
                MAX_SUPPORTED_SCHEMA_VERSION
            );
        }

        // 2. Existing v9 DB opens in RO without upgrading, and upgrades cleanly to v10 in RW.
        let v9_path = dir.path().join("legacy_v9.db");
        {
            let mut conn = Connection::open(&v9_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (
                    version INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    applied_at TEXT NOT NULL
                );",
            )
            .unwrap();
            for &(version, name, sql) in MIGRATIONS.iter().filter(|(v, _, _)| *v <= 9) {
                let tx = conn.transaction().unwrap();
                tx.execute_batch(sql).unwrap();
                tx.execute(
                    "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                    params![version, name, Utc::now().to_rfc3339()],
                )
                .unwrap();
                tx.commit().unwrap();
            }
        }
        {
            let db_ro = Database::open_read_only(&v9_path).unwrap();
            assert_eq!(db_ro.status().unwrap().schema_version, 9);
        }
        {
            let db = Database::open(&v9_path).unwrap();
            assert_eq!(db.status().unwrap().schema_version, MAX_SUPPORTED_SCHEMA_VERSION);
        }

        // 3. Empty 0-byte file: open_read_only rejects without mutating; open initializes v10.
        let empty_path = dir.path().join("empty.db");
        fs::write(&empty_path, b"").unwrap();
        match Database::open_read_only(&empty_path) {
            Err(DbError::UnsupportedSchema(_)) => {}
            Ok(_) => panic!("expected UnsupportedSchema for empty RO db, got Ok"),
            Err(other) => panic!("expected UnsupportedSchema for empty RO db, got {other}"),
        }
        assert!(fs::read(&empty_path).unwrap().is_empty());
        assert!(!has_any_sidecar(&empty_path));

        let db = Database::open(&empty_path).unwrap();
        assert_eq!(db.status().unwrap().schema_version, MAX_SUPPORTED_SCHEMA_VERSION);
    }

    #[test]
    fn rejects_v11_1003_and_unknown_generations_without_mutating_input() {
        let dir = tempfile::tempdir().unwrap();

        for wal_mode in [false, true] {
            let suffix = if wal_mode { "wal" } else { "del" };

            // v11 via PRAGMA user_version = 11
            let p_v11_uv = dir.path().join(format!("v11_uv_{suffix}.db"));
            create_standalone_db(
                &p_v11_uv,
                wal_mode,
                "CREATE TABLE storage_config(storage_key INTEGER PRIMARY KEY, id TEXT NOT NULL);
                 PRAGMA user_version = 11;",
            );
            assert_rejected_and_immutable(&p_v11_uv, "schema v11");

            // v11 via schema_migrations version = 11 (user_version = 0)
            let p_v11_mig = dir.path().join(format!("v11_mig_{suffix}.db"));
            create_standalone_db(
                &p_v11_mig,
                wal_mode,
                "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
                 INSERT INTO schema_migrations VALUES (10, 'v10', '2026-12-01T00:00:00Z');
                 INSERT INTO schema_migrations VALUES (11, 'v11_product', '2026-12-14T00:00:00Z');",
            );
            assert_rejected_and_immutable(&p_v11_mig, "newer than supported v10");

            // Prototype 1003 (user_version = 1003 + source_version column in schema_migrations)
            let p_1003 = dir.path().join(format!("proto_1003_{suffix}.db"));
            create_standalone_db(
                &p_1003,
                wal_mode,
                "CREATE TABLE schema_migrations(source_version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
                 INSERT INTO schema_migrations VALUES (10, 'v10', '2026-12-01T00:00:00Z');
                 CREATE TABLE storage_config(storage_key INTEGER PRIMARY KEY, id TEXT NOT NULL);
                 PRAGMA user_version = 1003;",
            );
            assert_rejected_and_immutable(&p_1003, "user_version=1003");

            // Non-empty DB without schema_migrations (possible v11 or foreign SQLite DB)
            let p_foreign = dir.path().join(format!("foreign_{suffix}.db"));
            create_standalone_db(
                &p_foreign,
                wal_mode,
                "CREATE TABLE asset_contents(asset_id INTEGER, content_id INTEGER);",
            );
            assert_rejected_and_immutable(&p_foreign, "without v10 schema_migrations");
        }

        // Prototype 1001 / 1002
        for proto in [1001, 1002] {
            let p = dir.path().join(format!("proto_{proto}.db"));
            create_standalone_db(
                &p,
                false,
                &format!("CREATE TABLE t(x INTEGER); PRAGMA user_version = {proto};"),
            );
            assert_rejected_and_immutable(&p, &format!("user_version={proto}"));
        }

        // Unknown user_version (positive & negative)
        for uv in [99, -1] {
            let p = dir.path().join(format!("unknown_uv_{uv}.db"));
            create_standalone_db(
                &p,
                false,
                &format!("CREATE TABLE t(x INTEGER); PRAGMA user_version = {uv};"),
            );
            assert_rejected_and_immutable(&p, &format!("user_version={uv}"));
        }

        // catalog_meta schema_version = '11' even if user_version=0 & schema_migrations=10
        let p_meta_v11 = dir.path().join("meta_v11.db");
        create_standalone_db(
            &p_meta_v11,
            false,
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
             INSERT INTO schema_migrations VALUES (10, 'v10', '2026-12-01T00:00:00Z');
             CREATE TABLE catalog_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO catalog_meta VALUES ('schema_version', '11', '2026-12-14T00:00:00Z');",
        );
        assert_rejected_and_immutable(&p_meta_v11, "catalog_meta schema_version='11'");

        // schema_migrations missing 'version' column (with user_version = 0)
        let p_no_col = dir.path().join("no_version_col.db");
        create_standalone_db(
            &p_no_col,
            false,
            "CREATE TABLE schema_migrations(source_version INTEGER PRIMARY KEY);",
        );
        assert_rejected_and_immutable(&p_no_col, "missing expected 'version' column");

        // schema_migrations empty
        let p_empty_mig = dir.path().join("empty_mig.db");
        create_standalone_db(
            &p_empty_mig,
            false,
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);",
        );
        assert_rejected_and_immutable(&p_empty_mig, "schema_migrations table is empty");

        // schema_migrations invalid version (0 and non-integer)
        let p_zero_ver = dir.path().join("zero_ver.db");
        create_standalone_db(
            &p_zero_ver,
            false,
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
             INSERT INTO schema_migrations VALUES (0, 'bad', '2026-12-14T00:00:00Z');",
        );
        assert_rejected_and_immutable(&p_zero_ver, "invalid version 0");

        let p_text_ver = dir.path().join("text_ver.db");
        create_standalone_db(
            &p_text_ver,
            false,
            "CREATE TABLE schema_migrations(version TEXT, name TEXT, applied_at TEXT);
             INSERT INTO schema_migrations VALUES ('11', 'v11', '2026-12-14T00:00:00Z');",
        );
        assert_rejected_and_immutable(&p_text_ver, "non-integer version");
    }

    #[test]
    fn run_migrations_direct_rejects_without_creating_ddl() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE v11_marker(id INTEGER PRIMARY KEY);
             PRAGMA user_version = 11;",
        )
        .unwrap();

        match run_migrations(&mut conn) {
            Err(DbError::UnsupportedSchema(msg)) => assert!(msg.contains("schema v11")),
            other => panic!("expected UnsupportedSchema, got {other:?}"),
        }

        let has_schema_migrations: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migrations')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !has_schema_migrations,
            "run_migrations must not create schema_migrations on rejected DB"
        );
    }

    #[test]
    fn rejects_active_wal_v11_db_without_mutating_main_or_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("active_v11.db");

        // Create a WAL DB with user_version=11 and keep a reader open so -wal/-shm remain on disk.
        let writer = Connection::open(&db_path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE v11_only(id INTEGER PRIMARY KEY);
                 PRAGMA user_version = 11;",
            )
            .unwrap();
        let reader = Connection::open(&db_path).unwrap();
        let tx = reader.unchecked_transaction().unwrap();
        let _: i64 = tx
            .query_row("SELECT COUNT(*) FROM v11_only", [], |r| r.get(0))
            .unwrap();

        let wal_path = dir.path().join("active_v11.db-wal");
        assert!(wal_path.exists(), "WAL file should exist while reader holds tx");
        let main_before = fs::read(&db_path).unwrap();
        let wal_before = fs::read(&wal_path).unwrap();

        assert!(matches!(
            Database::open(&db_path),
            Err(DbError::UnsupportedSchema(_))
        ));
        assert!(matches!(
            Database::open_read_only(&db_path),
            Err(DbError::UnsupportedSchema(_))
        ));

        assert_eq!(fs::read(&db_path).unwrap(), main_before);
        assert_eq!(fs::read(&wal_path).unwrap(), wal_before);

        drop(tx);
        drop(reader);
        drop(writer);
    }
}
