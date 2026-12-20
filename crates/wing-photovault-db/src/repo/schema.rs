use std::collections::BTreeMap;
use std::sync::OnceLock;

use rusqlite::{Connection, OptionalExtension};

use crate::error::{DbError, DbResult};

/// Canonical Catalog version number.
pub const SCHEMA_VERSION: i64 = 11;

/// Canonical single migration name recorded in `schema_migrations`.
pub const MIGRATION_NAME: &str = "v11_initial";

/// Canonical Catalog DDL (single source of truth shared with `crates/wing-photovault-db/src/schema.sql`).
pub const SCHEMA_SQL: &str = include_str!("../schema.sql");

#[derive(Debug, Clone, PartialEq, Eq)]
struct ColumnSig {
    cid: i64,
    name: String,
    col_type: String,
    notnull: i64,
    dflt_value: Option<String>,
    pk: i64,
    hidden: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ForeignKeySig {
    table: String,
    from: String,
    to: String,
    on_update: String,
    on_delete: String,
    match_clause: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableSig {
    normalized_sql: String,
    columns: Vec<ColumnSig>,
    foreign_keys: Vec<ForeignKeySig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexSig {
    normalized_sql: String,
    columns: Vec<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SchemaSnapshot {
    tables: BTreeMap<String, TableSig>,
    indexes: BTreeMap<String, IndexSig>,
    triggers: BTreeMap<String, String>,
    views: Vec<String>,
}

fn normalize_sql(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_single_quote = false;
    let mut pending_space = false;

    for ch in raw.chars() {
        if in_single_quote {
            out.push(ch);
            if ch == '\'' {
                in_single_quote = false;
            }
            continue;
        }
        if ch == '\'' {
            if pending_space && !out.is_empty() && !out.ends_with(['(', ',', '=']) {
                out.push(' ');
            }
            pending_space = false;
            in_single_quote = true;
            out.push(ch);
            continue;
        }
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if matches!(ch, '(' | ')' | ',' | '=' | ';') {
            pending_space = false;
            out.push(ch);
            continue;
        }
        if pending_space && !out.is_empty() && !out.ends_with(['(', ',', '=']) {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }

    out.trim_end_matches(';').to_string()
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn snapshot_schema(conn: &Connection) -> DbResult<SchemaSnapshot> {
    let mut raw_tables: BTreeMap<String, String> = BTreeMap::new();
    let mut raw_indexes: BTreeMap<String, String> = BTreeMap::new();
    let mut triggers: BTreeMap<String, String> = BTreeMap::new();
    let mut views: Vec<String> = Vec::new();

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
                "table" => {
                    raw_tables.insert(name, normalize_sql(sql.as_deref().unwrap_or("")));
                }
                "index" => {
                    if let Some(s) = sql {
                        raw_indexes.insert(name, normalize_sql(&s));
                    }
                }
                "trigger" => {
                    triggers.insert(name, normalize_sql(sql.as_deref().unwrap_or("")));
                }
                "view" => {
                    views.push(name);
                }
                _ => {}
            }
        }
    }

    let mut tables = BTreeMap::new();
    for (name, normalized_sql) in raw_tables {
        let qname = quote_ident(&name);
        let mut columns = Vec::new();
        {
            let mut stmt = conn.prepare(&format!("PRAGMA table_xinfo({qname})"))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                columns.push(ColumnSig {
                    cid: row.get(0)?,
                    name: row.get(1)?,
                    col_type: row.get(2)?,
                    notnull: row.get(3)?,
                    dflt_value: row.get(4)?,
                    pk: row.get(5)?,
                    hidden: row.get(6)?,
                });
            }
        }
        let mut foreign_keys = Vec::new();
        {
            let mut stmt = conn.prepare(&format!("PRAGMA foreign_key_list({qname})"))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                foreign_keys.push(ForeignKeySig {
                    table: row.get(2)?,
                    from: row.get(3)?,
                    to: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    on_update: row.get(5)?,
                    on_delete: row.get(6)?,
                    match_clause: row.get(7)?,
                });
            }
        }
        foreign_keys.sort();
        tables.insert(
            name,
            TableSig {
                normalized_sql,
                columns,
                foreign_keys,
            },
        );
    }

    let mut indexes = BTreeMap::new();
    for (name, normalized_sql) in raw_indexes {
        let qname = quote_ident(&name);
        let mut columns = Vec::new();
        {
            let mut stmt = conn.prepare(&format!("PRAGMA index_info({qname})"))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                columns.push(row.get(2)?);
            }
        }
        indexes.insert(
            name,
            IndexSig {
                normalized_sql,
                columns,
            },
        );
    }

    views.sort();
    Ok(SchemaSnapshot {
        tables,
        indexes,
        triggers,
        views,
    })
}

// Disposable scan evidence. Existing catalogs acquire it on a complete scan.
// Validate its exact DDL whenever present, including the cascading file reference.
pub(crate) const IDENTITY_CACHE: &str = "CREATE TABLE IF NOT EXISTS scan_identity (
 file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
 host TEXT NOT NULL, token TEXT, content_id INTEGER NOT NULL,
 verified INTEGER NOT NULL, rel_path TEXT NOT NULL, storage_key INTEGER NOT NULL
) STRICT";

fn expected_schema() -> &'static SchemaSnapshot {
    static EXPECTED: OnceLock<SchemaSnapshot> = OnceLock::new();
    EXPECTED.get_or_init(|| {
        let conn = Connection::open_in_memory()
            .expect("failed to open in-memory SQLite for reference DDL");
        conn.execute_batch(SCHEMA_SQL)
            .expect("canonical crates/wing-photovault-db/src/schema.sql must execute cleanly");
        conn.execute_batch(IDENTITY_CACHE)
            .expect("scan identity cache DDL");
        snapshot_schema(&conn).expect("failed to snapshot canonical schema")
    })
}

/// Detect whether a `user_version = 0` database is a WING PhotoVault v10 (v1..=v10) catalog
/// so we can give clear migration instructions instead of a generic error.
fn detect_v10_schema_version(conn: &Connection) -> DbResult<Option<i64>> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }

    let mut has_version_col = false;
    {
        let mut stmt = conn.prepare("PRAGMA table_info(schema_migrations)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(1)? == "version" {
                has_version_col = true;
                break;
            }
        }
    }
    if !has_version_col {
        return Ok(None);
    }

    let mut stmt = conn.prepare("SELECT typeof(version), version FROM schema_migrations")?;
    let mut rows = stmt.query([])?;
    let mut count = 0usize;
    let mut min_v = i64::MAX;
    let mut max_v = i64::MIN;
    while let Some(row) = rows.next()? {
        count += 1;
        let ty: String = row.get(0)?;
        if ty != "integer" {
            return Ok(None);
        }
        let v: i64 = row.get(1)?;
        min_v = min_v.min(v);
        max_v = max_v.max(v);
    }
    if count > 0 && min_v >= 1 && max_v <= 10 {
        Ok(Some(max_v))
    } else {
        Ok(None)
    }
}

/// Strictly validate that `conn` is a canonical Catalog database.
///
/// Enforces all D1/D2 contract rules without executing any writes or DDL:
/// 1. `PRAGMA user_version = 11` (rejects prototype `1001..=1003`, empty DBs, and unknown versions).
/// 2. `schema_migrations` contains the single row `(11, 'v11_initial')` with integer `applied_at`.
/// 3. `catalog_meta` contains `('schema_version', '11')` as text.
/// 4. All 22 tables, columns, types, constraints, foreign keys, indexes, and triggers match
///    `crates/wing-photovault-db/src/schema.sql`, with no unexpected tables, views, indexes, or triggers.
pub(crate) fn validate_schema(conn: &Connection) -> DbResult<()> {
    let user_version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    match user_version {
        SCHEMA_VERSION => {}
        0 => {
            let user_objects: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                 WHERE type IN ('table', 'view') AND LOWER(name) NOT GLOB 'sqlite_*'",
                [],
                |r| r.get(0),
            )?;
            if user_objects == 0 {
                return Err(DbError::UnsupportedSchema(
                    "database is empty or uninitialized; WING PhotoVault does not auto-initialize existing files (use explicit initialization on a new unused path)".to_string(),
                ));
            }
            if let Some(v10_ver) = detect_v10_schema_version(conn)? {
                return Err(DbError::UnsupportedSchema(format!(
                    "schema v10 database detected (schema_migrations v{v10_ver}). Initialize a separate catalog and scan the media."
                )));
            }
            return Err(DbError::UnsupportedSchema(
                "unsupported database schema (user_version=0 is not a supported catalog)"
                    .to_string(),
            ));
        }
        1001..=1003 => {
            return Err(DbError::UnsupportedSchema(format!(
                "prototype schema format (user_version={user_version}) is for benchmark/prototype use only and is not supported by WING PhotoVault"
            )));
        }
        other => {
            return Err(DbError::UnsupportedSchema(format!(
                "unsupported schema v{other} (user_version={other}, expected {SCHEMA_VERSION})"
            )));
        }
    }

    // Compare structural schema against canonical `crates/wing-photovault-db/src/schema.sql` first so missing
    // tables/columns are reported cleanly as UnsupportedSchema rather than raw SQLite errors.
    let actual = snapshot_schema(conn)?;
    let expected = expected_schema();

    if !actual.views.is_empty() {
        return Err(DbError::UnsupportedSchema(format!(
            "unexpected view(s) in database: {}",
            actual.views.join(", ")
        )));
    }

    for name in expected.tables.keys() {
        if name != "scan_identity" && !actual.tables.contains_key(name) {
            return Err(DbError::UnsupportedSchema(format!(
                "missing required table '{name}'"
            )));
        }
    }
    for name in actual.tables.keys() {
        if !expected.tables.contains_key(name) {
            return Err(DbError::UnsupportedSchema(format!(
                "unexpected table '{name}' in database"
            )));
        }
    }
    for (name, exp_tbl) in &expected.tables {
        if name == "scan_identity" && !actual.tables.contains_key(name) {
            continue;
        }
        let act_tbl = &actual.tables[name];
        if act_tbl.columns != exp_tbl.columns {
            return Err(DbError::UnsupportedSchema(format!(
                "column definition mismatch in table '{name}'"
            )));
        }
        if act_tbl.foreign_keys != exp_tbl.foreign_keys {
            return Err(DbError::UnsupportedSchema(format!(
                "foreign key mismatch in table '{name}'"
            )));
        }
        if act_tbl.normalized_sql != exp_tbl.normalized_sql {
            return Err(DbError::UnsupportedSchema(format!(
                "table DDL/constraint mismatch in table '{name}'"
            )));
        }
    }

    for name in expected.indexes.keys() {
        if !actual.indexes.contains_key(name) {
            return Err(DbError::UnsupportedSchema(format!(
                "missing required index '{name}'"
            )));
        }
    }
    for name in actual.indexes.keys() {
        if !expected.indexes.contains_key(name) {
            return Err(DbError::UnsupportedSchema(format!(
                "unexpected index '{name}' in database"
            )));
        }
    }
    for (name, exp_idx) in &expected.indexes {
        let act_idx = &actual.indexes[name];
        if act_idx != exp_idx {
            return Err(DbError::UnsupportedSchema(format!(
                "index definition mismatch for index '{name}'"
            )));
        }
    }

    for name in expected.triggers.keys() {
        if !actual.triggers.contains_key(name) {
            return Err(DbError::UnsupportedSchema(format!(
                "missing required trigger '{name}'"
            )));
        }
    }
    for name in actual.triggers.keys() {
        if !expected.triggers.contains_key(name) {
            return Err(DbError::UnsupportedSchema(format!(
                "unexpected trigger '{name}' in database"
            )));
        }
    }
    for (name, exp_trg) in &expected.triggers {
        if &actual.triggers[name] != exp_trg {
            return Err(DbError::UnsupportedSchema(format!(
                "trigger definition mismatch for trigger '{name}'"
            )));
        }
    }

    // Indicator 2: `schema_migrations` must contain the single row `(11, 'v11_initial')`.
    {
        let mut stmt = conn.prepare(
            "SELECT typeof(version), version, typeof(name), name, typeof(applied_at)
             FROM schema_migrations",
        )?;
        let entries: Vec<(String, i64, String, String, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if entries.is_empty() {
            return Err(DbError::UnsupportedSchema(
                "inconsistent schema_migrations: table is empty (expected single row (11, 'v11_initial'))"
                    .to_string(),
            ));
        }
        if entries.len() != 1 {
            return Err(DbError::UnsupportedSchema(format!(
                "inconsistent schema_migrations: expected a single (11, 'v11_initial') row, found {}",
                entries.len()
            )));
        }
        let (ver_ty, ver, name_ty, name, applied_ty) = &entries[0];
        if ver_ty != "integer"
            || *ver != SCHEMA_VERSION
            || name_ty != "text"
            || name != MIGRATION_NAME
            || applied_ty != "integer"
        {
            return Err(DbError::UnsupportedSchema(format!(
                "inconsistent schema_migrations row: expected ({SCHEMA_VERSION}, '{MIGRATION_NAME}', integer), got ({ver}, '{name}', {applied_ty})"
            )));
        }
    }

    // Indicator 3: `catalog_meta` must contain `('schema_version', '11')` as text
    // and a valid positive base-10 integer `catalog_generation`.
    let meta_ver: Option<(String, String)> = conn
        .query_row(
            "SELECT typeof(value), value FROM catalog_meta WHERE key = 'schema_version'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match meta_ver {
        Some((ty, val)) if ty == "text" && val == "11" => {}
        Some((ty, val)) => {
            return Err(DbError::UnsupportedSchema(format!(
                "inconsistent catalog_meta schema_version: expected text '11', got {ty} '{val}'"
            )));
        }
        None => {
            return Err(DbError::UnsupportedSchema(
                "missing required catalog_meta entry 'schema_version' = '11'".to_string(),
            ));
        }
    }

    // Every output of the retired converter carries this history, even if
    // copied or restored without its original sidecars. Never adopt it as native.
    let converted: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.source_migrations)",
        [],
        |r| r.get(0),
    )?;
    if converted {
        return Err(DbError::UnsupportedSchema(
            "legacy converted catalog. Initialize a separate catalog and scan the media.".into(),
        ));
    }
    let _ = read_and_validate_catalog_generation(conn)?;

    Ok(())
}

/// Strictly read and validate `catalog_meta.catalog_generation` as a positive base-10 integer (`>= 1`).
///
/// Rejects missing rows, non-TEXT storage types, empty/non-numeric strings, leading zeros (`"0"`, `"01"`),
/// negative numbers, and `i64` overflow instead of silently coercing via SQLite `CAST(... AS INTEGER)`.
pub(crate) fn read_and_validate_catalog_generation(conn: &Connection) -> DbResult<i64> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT typeof(value), value FROM catalog_meta WHERE key = 'catalog_generation'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((ty, raw)) = row else {
        return Err(DbError::UnsupportedSchema(
            "missing required catalog_meta entry 'catalog_generation'".to_string(),
        ));
    };
    if ty != "text" {
        return Err(DbError::UnsupportedSchema(format!(
            "invalid catalog_meta catalog_generation type '{ty}' (expected text)"
        )));
    }
    parse_positive_generation(&raw)
}

pub(crate) fn parse_positive_generation(raw: &str) -> DbResult<i64> {
    if raw.is_empty()
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err(DbError::UnsupportedSchema(format!(
            "invalid catalog_meta catalog_generation value '{raw}' (expected positive base-10 integer >= 1)"
        )));
    }
    let parsed = raw.parse::<i64>().map_err(|_| {
        DbError::UnsupportedSchema(format!(
            "catalog_meta catalog_generation value '{raw}' overflows signed 64-bit integer"
        ))
    })?;
    if parsed < 1 {
        return Err(DbError::UnsupportedSchema(format!(
            "invalid catalog_meta catalog_generation value '{raw}' (must be >= 1, 0 is not allowed)"
        )));
    }
    Ok(parsed)
}
