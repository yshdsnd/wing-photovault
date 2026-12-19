//! Isolated Schema v10 reader and strict generation gate for `wingpv-migrate`.
//! The source schema and its validation are owned by this tool.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use rusqlite::Connection;

use crate::error::{MigrationError, MigrationErrorKind, MigrationResult, MigrationStage};

/// Canonical v10 migration history (versions 1..=10).
pub const CANONICAL_V10_MIGRATIONS: &[(i64, &str)] = &[
    (1, "v1_initial_schema"),
    (2, "v2_multihost_permissions_and_verification"),
    (3, "v3_storage_presence_stem_index"),
    (4, "v4_operation_journal"),
    (5, "v5_quarantine_records"),
    (6, "v6_storage_priority"),
    (7, "v7_summary_cache_and_perf_indexes"),
    (8, "v8_conflict_rel_path_index"),
    (9, "v9_trash_records"),
    (10, "v10_storage_backup_domain"),
];

/// Terminal states in v10 `operation_journal`. Any other state (including unknown states)
/// is treated as an unfinished operation and blocks migration.
pub const TERMINAL_JOURNAL_STATES: &[&str] = &[
    "committed",
    "failed",
    "rolled_back",
    "resolved",
    "ignored",
];

/// Canonical v10 DDL used ONLY in-memory to build the reference schema snapshot and
/// synthetic test fixtures. Never applied to user input databases.
pub const CANONICAL_V10_SCHEMA_SQL: &str = r#"
CREATE TABLE schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL
);

CREATE TABLE storages (
    id              TEXT PRIMARY KEY,
    root_path       TEXT NOT NULL,
    media_type      TEXT NOT NULL,
    tier            TEXT NOT NULL,
    volume_id       TEXT,
    last_seen_at    TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    access_mode     TEXT NOT NULL DEFAULT 'managed',
    backup_mode     TEXT NOT NULL DEFAULT 'none',
    status          TEXT NOT NULL DEFAULT 'online',
    failure_domain  TEXT,
    priority        INTEGER NOT NULL DEFAULT 0,
    backup_domain   TEXT
);

CREATE TABLE assets (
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
    updated_at          TEXT NOT NULL,
    public_id           TEXT
);

CREATE TABLE contents (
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

CREATE TABLE content_metadata (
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

CREATE TABLE scan_runs (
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

CREATE TABLE files (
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
    last_seen_at        TEXT,
    last_verified_at    TEXT,
    UNIQUE(storage_id, rel_path)
);

CREATE TABLE hosts (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    os              TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);

CREATE TABLE storage_mounts (
    storage_id      TEXT NOT NULL REFERENCES storages(id) ON DELETE CASCADE,
    host_id         TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    root_path       TEXT NOT NULL,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (storage_id, host_id)
);

CREATE TABLE operation_journal (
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

CREATE TABLE quarantine_records (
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
    status          TEXT NOT NULL DEFAULT 'quarantined',
    quarantined_at  TEXT NOT NULL,
    restored_at     TEXT
);

CREATE TABLE catalog_meta (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE TABLE summary_cache (
    cache_key    TEXT PRIMARY KEY,
    generation   INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    computed_at  TEXT NOT NULL
);

CREATE TABLE trash_records (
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
    status          TEXT NOT NULL DEFAULT 'trashed',
    trashed_at      TEXT NOT NULL,
    expires_at      TEXT,
    restored_at     TEXT,
    deleted_at      TEXT
);

CREATE INDEX idx_files_storage_presence ON files(storage_id, presence);
CREATE INDEX idx_files_content_id ON files(content_id);
CREATE INDEX idx_files_asset_id ON files(asset_id);
CREATE INDEX idx_files_stem_ext ON files(file_stem, ext);
CREATE INDEX idx_contents_size ON contents(byte_size);
CREATE INDEX idx_contents_format ON contents(format);
CREATE INDEX idx_assets_captured_at ON assets(captured_at);
CREATE INDEX idx_assets_camera_lens ON assets(camera_model, lens_model);
CREATE INDEX idx_assets_rating_pick ON assets(rating, pick_status);
CREATE UNIQUE INDEX idx_assets_public_id ON assets(public_id);
CREATE INDEX idx_assets_captured_id ON assets(captured_at DESC, id ASC);
CREATE INDEX idx_files_last_verified ON files(storage_id, last_verified_at);
CREATE INDEX idx_files_storage_presence_stem ON files(storage_id, presence, file_stem);
CREATE INDEX idx_op_journal_group ON operation_journal(op_group_id);
CREATE INDEX idx_op_journal_state ON operation_journal(state, updated_at DESC);
CREATE INDEX idx_op_journal_type_created ON operation_journal(op_type, created_at DESC);
CREATE INDEX idx_quarantine_status ON quarantine_records(status, quarantined_at DESC);
CREATE INDEX idx_quarantine_file_id ON quarantine_records(file_id);
CREATE INDEX idx_files_presence_content_storage ON files(presence, content_id, storage_id);
CREATE INDEX idx_files_presence_rel_path_storage_content ON files(presence, rel_path, storage_id, content_id);
CREATE INDEX idx_trash_status ON trash_records(status, trashed_at DESC);
CREATE INDEX idx_trash_expires ON trash_records(status, expires_at);
CREATE INDEX idx_trash_file_id ON trash_records(file_id);
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
struct V10ColSig {
    name: String,
    col_type: String,
    notnull: i64,
    pk: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct V10IndexColSig {
    seqno: i64,
    cid: i64,
    name: Option<String>,
    desc: i64,
    coll: String,
    key: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct V10IndexSig {
    table: String,
    unique: i64,
    origin: String,
    partial: i64,
    columns: Vec<V10IndexColSig>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct V10AutoIndexSig {
    unique: i64,
    origin: String,
    partial: i64,
    columns: Vec<V10IndexColSig>,
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Clone)]
struct V10ForeignKeyColumn {
    seq: i64,
    parent: String,
    from: String,
    to: Option<String>,
    on_update: String,
    on_delete: String,
}

type V10ForeignKey = Vec<V10ForeignKeyColumn>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct V10SchemaSig {
    foreign_keys: BTreeMap<String, Vec<V10ForeignKey>>,
    tables: BTreeMap<String, Vec<V10ColSig>>,
    indexes: BTreeMap<String, V10IndexSig>,
    auto_indexes: BTreeMap<String, Vec<V10AutoIndexSig>>,
    views: Vec<String>,
    triggers: Vec<String>,
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn snapshot_v10_schema(conn: &Connection) -> Result<V10SchemaSig, rusqlite::Error> {
    let mut table_names = Vec::new();
    let mut index_names = Vec::new();
    let mut views = Vec::new();
    let mut triggers = Vec::new();

    {
        let mut stmt = conn.prepare(
            "SELECT type, name, sql FROM sqlite_schema
             WHERE LOWER(name) NOT GLOB 'sqlite_*'
             ORDER BY type, name",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let obj_type: String = row.get(0)?;
            let name: String = row.get(1)?;
            let sql: Option<String> = row.get(2)?;
            match obj_type.as_str() {
                "table" => table_names.push(name),
                "index" => {
                    if sql.is_some() {
                        index_names.push(name);
                    }
                }
                "view" => views.push(name),
                "trigger" => triggers.push(name),
                _ => {}
            }
        }
    }

    let mut foreign_keys = BTreeMap::new();
    let mut tables = BTreeMap::new();
    let mut index_meta: BTreeMap<String, (String, i64, String, i64)> = BTreeMap::new();
    let mut auto_indexes: BTreeMap<String, Vec<V10AutoIndexSig>> = BTreeMap::new();
    for t in &table_names {
        let q = quote_ident(t);
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({q})"))?;
        let mut rows = stmt.query([])?;
        let mut cols = Vec::new();
        while let Some(r) = rows.next()? {
            cols.push(V10ColSig {
                name: r.get(1)?,
                col_type: r.get::<_, String>(2)?.to_ascii_uppercase(),
                notnull: r.get(3)?,
                pk: r.get(5)?,
            });
        }
        tables.insert(t.clone(), cols);

        // SQLite assigns ids by declaration order. Preserve composite key grouping
        // and column order, then compare the constraints as a multiset.
        let mut keys = BTreeMap::<i64, V10ForeignKey>::new();
        let mut stmt = conn.prepare(&format!("PRAGMA foreign_key_list({q})"))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            keys.entry(r.get(0)?)
                .or_default()
                .push(V10ForeignKeyColumn {
                    seq: r.get(1)?,
                    parent: r.get(2)?,
                    from: r.get(3)?,
                    to: r.get(4)?,
                    on_update: r.get(5)?,
                    on_delete: r.get(6)?,
                });
        }
        let mut keys: Vec<_> = keys.into_values().collect();
        for key in &mut keys {
            key.sort();
        }
        keys.sort();
        foreign_keys.insert(t.clone(), keys);

        let mut table_autos = Vec::new();
        let mut il_stmt = conn.prepare(&format!("PRAGMA index_list({q})"))?;
        let mut il_rows = il_stmt.query([])?;
        while let Some(r) = il_rows.next()? {
            let idx_name: String = r.get(1)?;
            let unique: i64 = r.get(2)?;
            let origin: String = r.get(3)?;
            let partial: i64 = r.get(4)?;
            if origin == "c" {
                index_meta.insert(idx_name, (t.clone(), unique, origin, partial));
            } else {
                // Capture UNIQUE ('u') and PRIMARY KEY ('pk') auto-indexes created by table DDL.
                let iq = quote_ident(&idx_name);
                let mut x_stmt = conn.prepare(&format!("PRAGMA index_xinfo({iq})"))?;
                let mut x_rows = x_stmt.query([])?;
                let mut x_cols = Vec::new();
                while let Some(xr) = x_rows.next()? {
                    x_cols.push(V10IndexColSig {
                        seqno: xr.get(0)?,
                        cid: xr.get(1)?,
                        name: xr.get(2)?,
                        desc: xr.get(3)?,
                        coll: xr.get(4)?,
                        key: xr.get(5)?,
                    });
                }
                table_autos.push(V10AutoIndexSig {
                    unique,
                    origin,
                    partial,
                    columns: x_cols,
                });
            }
        }
        table_autos.sort();
        auto_indexes.insert(t.clone(), table_autos);
    }

    let mut indexes = BTreeMap::new();
    for idx in index_names {
        let q = quote_ident(&idx);
        let mut stmt = conn.prepare(&format!("PRAGMA index_xinfo({q})"))?;
        let mut rows = stmt.query([])?;
        let mut cols = Vec::new();
        while let Some(r) = rows.next()? {
            cols.push(V10IndexColSig {
                seqno: r.get(0)?,
                cid: r.get(1)?,
                name: r.get(2)?,
                desc: r.get(3)?,
                coll: r.get(4)?,
                key: r.get(5)?,
            });
        }
        let (table, unique, origin, partial) = index_meta
            .remove(&idx)
            .unwrap_or_else(|| (String::new(), -1, String::new(), -1));
        indexes.insert(
            idx,
            V10IndexSig {
                table,
                unique,
                origin,
                partial,
                columns: cols,
            },
        );
    }

    views.sort();
    triggers.sort();
    Ok(V10SchemaSig {
        foreign_keys,
        tables,
        indexes,
        auto_indexes,
        views,
        triggers,
    })
}

fn expected_v10_schema() -> &'static V10SchemaSig {
    static EXPECTED: OnceLock<V10SchemaSig> = OnceLock::new();
    EXPECTED.get_or_init(|| {
        let conn = Connection::open_in_memory()
            .expect("failed to open in-memory SQLite for canonical v10 schema");
        conn.execute_batch(CANONICAL_V10_SCHEMA_SQL)
            .expect("canonical v10 schema DDL must execute cleanly");
        snapshot_v10_schema(&conn).expect("failed to snapshot canonical v10 schema")
    })
}

/// Check the structure of the closed source before reading any candidate rows.
///
/// Rejects:
/// - empty or uninitialized databases
/// - corrupted databases (`PRAGMA integrity_check`)
/// - prototype `1001..=1003`, `v11` (`user_version=11`), or any unknown `user_version != 0`
/// - missing/incomplete/extra `schema_migrations` history (must be exact `1..=10`)
/// - unexpected tables, columns, foreign keys, views, triggers, or missing indexes
pub(crate) fn validate_import_source(conn: &Connection) -> MigrationResult<()> {
    let stage = MigrationStage::ValidateSource;
    let map_sqlite = |e: rusqlite::Error| MigrationError::new(stage, MigrationErrorKind::Sqlite(e));

    // 1. Integrity check first to catch corrupt SQLite pages cleanly.
    let mut integrity_issues = Vec::new();
    {
        let mut stmt = conn.prepare("PRAGMA integrity_check").map_err(map_sqlite)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sqlite)?;
        for r in rows {
            let msg = r.map_err(map_sqlite)?;
            if !msg.eq_ignore_ascii_case("ok") {
                integrity_issues.push(msg);
            }
        }
    }
    if !integrity_issues.is_empty() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(format!(
                "source SQLite integrity_check failed: {}",
                integrity_issues.join("; ")
            )),
        ));
    }

    // 2. Generation guard via PRAGMA user_version.
    let user_version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(map_sqlite)?;
    match user_version {
        0 => {}
        11 => {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(
                    "source database is already Schema v11 (user_version=11); wingpv-migrate only accepts canonical v10 catalogs".to_string(),
                ),
            ));
        }
        1001..=1003 => {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "prototype format user_version={user_version} is not a valid migration source (only canonical v10 is accepted)"
                )),
            ));
        }
        other => {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "unknown source user_version={other} (expected 0 for canonical v10)"
                )),
            ));
        }
    }

    // 3. Reject empty / uninitialized DBs.
    let user_objects: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE type IN ('table', 'view') AND LOWER(name) NOT GLOB 'sqlite_*'",
            [],
            |r| r.get(0),
        )
        .map_err(map_sqlite)?;
    if user_objects == 0 {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(
                "source database is empty or uninitialized (expected canonical v10)".to_string(),
            ),
        ));
    }

    // 4. Verify exact canonical v10 schema structure (tables, columns, indexes, views, triggers).
    let actual = snapshot_v10_schema(conn).map_err(map_sqlite)?;
    let expected = expected_v10_schema();

    if !actual.views.is_empty() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(format!(
                "unexpected view(s) in v10 source: {:?}",
                actual.views
            )),
        ));
    }
    if !actual.triggers.is_empty() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(format!(
                "unexpected trigger(s) in v10 source: {:?}",
                actual.triggers
            )),
        ));
    }

    for name in actual.tables.keys() {
        if !expected.tables.contains_key(name) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "unexpected table '{name}' in v10 source (unrecognized schema extension)"
                )),
            ));
        }
    }
    for (name, exp_cols) in &expected.tables {
        let Some(act_cols) = actual.tables.get(name) else {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "missing required v10 table '{name}'"
                )),
            ));
        };
        if actual.foreign_keys.get(name) != expected.foreign_keys.get(name) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "table '{name}' foreign keys do not match canonical v10 schema"
                )),
            ));
        }
        if act_cols != exp_cols {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "table '{name}' columns do not match canonical v10 schema"
                )),
            ));
        }
    }
    for (table_name, exp_autos) in &expected.auto_indexes {
        if actual.auto_indexes.get(table_name) != Some(exp_autos) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "table '{table_name}' UNIQUE/PRIMARY KEY auto-indexes do not match canonical v10 schema"
                )),
            ));
        }
    }
    for (idx_name, exp_sig) in &expected.indexes {
        match actual.indexes.get(idx_name) {
            None => {
                return Err(MigrationError::new(
                    stage,
                    MigrationErrorKind::UnsupportedSourceSchema(format!(
                        "missing required v10 index '{idx_name}'"
                    )),
                ));
            }
            Some(act_sig) if act_sig != exp_sig => {
                return Err(MigrationError::new(
                    stage,
                    MigrationErrorKind::UnsupportedSourceSchema(format!(
                        "index '{idx_name}' definition (table/unique/partial/order/collation) does not match canonical v10 schema"
                    )),
                ));
            }
            Some(_) => {}
        }
    }
    for idx_name in actual.indexes.keys() {
        if !expected.indexes.contains_key(idx_name) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnsupportedSourceSchema(format!(
                    "unexpected index '{idx_name}' in v10 source"
                )),
            ));
        }
    }

    // 5. Verify exact canonical schema_migrations history 1..=10.
    let mut migrations: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT typeof(version), version, name FROM schema_migrations ORDER BY version ASC")
            .map_err(map_sqlite)?;
        let mut rows = stmt.query([]).map_err(map_sqlite)?;
        while let Some(r) = rows.next().map_err(map_sqlite)? {
            let ty: String = r.get(0).map_err(map_sqlite)?;
            if ty != "integer" {
                return Err(MigrationError::new(
                    stage,
                    MigrationErrorKind::UnsupportedSourceSchema(format!(
                        "schema_migrations.version has non-integer storage type '{ty}'"
                    )),
                ));
            }
            let ver: i64 = r.get(1).map_err(map_sqlite)?;
            let name: String = r.get(2).map_err(map_sqlite)?;
            migrations.push((ver, name));
        }
    }
    let expected_migs: Vec<(i64, String)> = CANONICAL_V10_MIGRATIONS
        .iter()
        .map(|(v, n)| (*v, (*n).to_string()))
        .collect();
    if migrations != expected_migs {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(format!(
                "schema_migrations history does not match canonical v10 (1..=10): found {} row(s) {:?}",
                migrations.len(),
                migrations.iter().map(|(v, _)| *v).collect::<Vec<_>>()
            )),
        ));
    }

    Ok(())
}

/// Full conversion additionally requires consistent references and no unfinished operations.
pub fn validate_v10_source(conn: &Connection) -> MigrationResult<()> {
    validate_import_source(conn)?;
    let stage = MigrationStage::ValidateSource;
    let map_sqlite = |e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e));
    // 6. Verify foreign_key_check == 0 violations.
    {
        let mut stmt = conn.prepare("PRAGMA foreign_key_check").map_err(map_sqlite)?;
        let mut rows = stmt.query([]).map_err(map_sqlite)?;
        if let Some(row) = rows.next().map_err(map_sqlite)? {
            let table: String = row.get(0).map_err(map_sqlite)?;
            let rowid: Option<i64> = row.get(1).map_err(map_sqlite)?;
            let parent: String = row.get(2).map_err(map_sqlite)?;
            let fkid: i64 = row.get(3).map_err(map_sqlite)?;
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::ConversionFailure {
                    location: crate::error::RowLocation::new(
                        table,
                        format!("fk#{fkid}"),
                        rowid
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| "unknown".to_string()),
                    ),
                    reason: format!("broken foreign key reference to parent table '{parent}'"),
                },
            ));
        }
    }

    // 7. Reject unfinished operations in operation_journal (including unknown states).
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, state FROM operation_journal
                 WHERE state NOT IN ('committed', 'failed', 'rolled_back', 'resolved', 'ignored')
                 ORDER BY id ASC",
            )
            .map_err(map_sqlite)?;
        let mut rows = stmt.query([]).map_err(map_sqlite)?;
        let mut count = 0i64;
        let mut first: Option<(i64, String)> = None;
        while let Some(r) = rows.next().map_err(map_sqlite)? {
            count += 1;
            if first.is_none() {
                first = Some((r.get(0).map_err(map_sqlite)?, r.get(1).map_err(map_sqlite)?));
            }
        }
        if let Some((first_id, first_state)) = first {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::UnfinishedOperations {
                    count,
                    first_id,
                    first_state,
                },
            ));
        }
    }

    Ok(())
}
