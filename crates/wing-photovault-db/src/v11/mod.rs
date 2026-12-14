//! Schema v11 database lifecycle: explicit initialization and strict generation guard.
//!
//! Kept isolated from the legacy v10 `Database` until D12 cutover so unported v10
//! callers never receive a v11 connection and no runtime v10/v11 branching is added.

pub mod schema;

use std::fs::{self, OpenOptions};
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::error::{DbError, DbResult};
use crate::repo::{configure_connection, register_regexp_function};

pub use schema::{SCHEMA_V11_SQL, V11_MIGRATION_NAME, V11_SCHEMA_VERSION};
use schema::validate_v11_schema;

/// Exclusive Schema v11 database handle.
///
/// Unlike legacy v10 `Database::open`, creation (`create_new`) and opening an existing
/// catalog (`open` / `open_read_only`) are strictly separated.
pub struct V11Database {
    conn: Connection,
}

impl V11Database {
    /// Explicitly initialize a brand-new Schema v11 database at an unused `path`.
    ///
    /// Fails closed if `path` already exists (including an existing 0-byte empty file)
    /// or if orphaned `-wal`/`-shm`/`-journal` sidecars exist for `path`.
    pub fn create_new(path: &Path) -> DbResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        if has_any_sidecar(path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing to initialize v11 database at '{}': SQLite sidecar (-wal/-shm/-journal) already exists",
                path.display()
            )));
        }

        // Atomic exclusive creation: refuses any existing file (including 0-byte files).
        OpenOptions::new().write(true).create_new(true).open(path)?;

        let init_res = (|| -> DbResult<Connection> {
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            configure_connection(&conn)?;
            conn.execute_batch(SCHEMA_V11_SQL)?;
            validate_v11_schema(&conn)?;
            register_regexp_function(&conn)?;
            Ok(conn)
        })();

        match init_res {
            Ok(conn) => Ok(Self { conn }),
            Err(err) => {
                cleanup_new_db_files(path);
                Err(err)
            }
        }
    }

    /// Create an in-memory Schema v11 database for unit tests.
    pub fn create_in_memory() -> DbResult<Self> {
        let conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        conn.execute_batch(SCHEMA_V11_SQL)?;
        validate_v11_schema(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Validate an existing database candidate strictly in read-only mode without
    /// mutating bytes or creating sidecar files.
    ///
    /// Shared across normal open, read-only / `--dry-run`, and backup/restore validation.
    pub fn validate_candidate(path: &Path) -> DbResult<()> {
        preflight_existing_v11_db(path)
    }

    /// Open an existing Schema v11 database in read-write mode.
    ///
    /// Never creates a missing file and never auto-initializes an empty or broken file.
    /// Validates the schema read-only before opening RW, and re-validates on the opened
    /// file handle before applying any connection PRAGMA (`journal_mode = WAL`, etc.).
    pub fn open(path: &Path) -> DbResult<Self> {
        ensure_existing_regular_file(path)?;
        preflight_existing_v11_db(path)?;

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // Re-validate on the opened handle before mutating any connection PRAGMAs
        // to defend against file replacement between preflight and open.
        validate_v11_schema(&conn)?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Open an existing Schema v11 database strictly in read-only mode (`--dry-run` / inspect).
    ///
    /// Rejects v10, prototype 1001..=1003, empty, missing, or structurally inconsistent
    /// databases without mutating input bytes or creating sidecar files.
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        ensure_existing_regular_file(path)?;
        preflight_existing_v11_db(path)?;

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        validate_v11_schema(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Return the schema version (`11`).
    pub fn schema_version(&self) -> DbResult<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// Return the current `catalog_generation` from `catalog_meta`.
    pub fn catalog_generation(&self) -> DbResult<i64> {
        let g: i64 = self.conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'",
            [],
            |r| r.get(0),
        )?;
        Ok(g)
    }

    /// Run SQLite `PRAGMA integrity_check` and return any reported issues (empty = healthy).
    pub fn integrity_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut issues = Vec::new();
        for row in rows {
            let msg = row?;
            if !msg.eq_ignore_ascii_case("ok") {
                issues.push(msg);
            }
        }
        Ok(issues)
    }

    /// Run SQLite `PRAGMA foreign_key_check` and return any violations (empty = healthy).
    pub fn foreign_key_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let mut rows = stmt.query([])?;
        let mut violations = Vec::new();
        while let Some(row) = rows.next()? {
            let table: String = row.get(0)?;
            let rowid: Option<i64> = row.get(1)?;
            let parent: String = row.get(2)?;
            let fkid: i64 = row.get(3)?;
            violations.push(format!(
                "table={table} rowid={rowid:?} parent={parent} fkid={fkid}"
            ));
        }
        Ok(violations)
    }

    /// Internal connection accessor for D3〜D10 repository modules.
    #[allow(dead_code)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Internal mutable connection accessor for D3〜D10 repository modules.
    #[allow(dead_code)]
    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

fn ensure_existing_regular_file(path: &Path) -> DbResult<()> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(DbError::InvalidInput(format!(
            "database path '{}' is not a regular file",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(DbError::InvalidInput(format!(
            "v11 database does not exist: '{}' (use explicit v11 initialization to create a new catalog)",
            path.display()
        ))),
        Err(e) => Err(e.into()),
    }
}

fn has_any_sidecar(path: &Path) -> DbResult<bool> {
    for ext in ["-wal", "-shm", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ext);
        if Path::new(&side).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn cleanup_new_db_files(path: &Path) {
    let _ = fs::remove_file(path);
    for ext in ["-wal", "-shm", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ext);
        let _ = fs::remove_file(Path::new(&side));
    }
}

/// Inspect an existing SQLite file strictly read-only before any RW open or PRAGMA change.
///
/// - When no `-wal`/`-shm`/`-journal` sidecars exist, opens with `immutable=1` so even a
///   closed WAL-mode DB is inspected without creating sidecars or touching mtime.
/// - When any sidecar exists (e.g. an active WAL DB), opens normal read-only (`query_only=ON`)
///   so committed WAL frames are never ignored.
fn preflight_existing_v11_db(path: &Path) -> DbResult<()> {
    ensure_existing_regular_file(path)?;
    let has_sidecar = has_any_sidecar(path)?;

    let ro_conn = if !has_sidecar {
        if let Some(path_str) = path.to_str() {
            #[cfg(windows)]
            let norm = path_str
                .strip_prefix(r"\\?\")
                .unwrap_or(path_str)
                .replace('\\', "/");
            #[cfg(not(windows))]
            let norm = path_str.to_string();
            let escaped = norm
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23");
            Connection::open_with_flags(
                format!("file:{escaped}?mode=ro&immutable=1"),
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        } else {
            open_ro_query_only(path)?
        }
    } else {
        open_ro_query_only(path)?
    };

    validate_v11_schema(&ro_conn)
}

fn open_ro_query_only(path: &Path) -> DbResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::Database;
    use tempfile::tempdir;

    fn checkpoint_and_close_v11(db: V11Database) {
        db.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(db);
    }

    fn make_standalone_v11(path: &Path) {
        let db = V11Database::create_new(path).unwrap();
        checkpoint_and_close_v11(db);
        assert!(
            !has_any_sidecar(path).unwrap(),
            "expected standalone v11 fixture: {}",
            path.display()
        );
    }

    fn mutate_v11_fixture(path: &Path, sql: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(sql).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);
        assert!(!has_any_sidecar(path).unwrap());
    }

    fn assert_v11_rejected_and_immutable(path: &Path, expected_substr: &str) {
        assert!(!has_any_sidecar(path).unwrap());
        let bytes_before = fs::read(path).unwrap();

        for (label, res) in [
            ("validate_candidate", V11Database::validate_candidate(path)),
            ("open", V11Database::open(path).map(|_| ())),
            (
                "open_read_only",
                V11Database::open_read_only(path).map(|_| ()),
            ),
        ] {
            match res {
                Err(DbError::UnsupportedSchema(msg)) => {
                    assert!(
                        msg.contains(expected_substr),
                        "{label} error '{msg}' did not contain '{expected_substr}' for {}",
                        path.display()
                    );
                }
                Ok(()) => panic!("{label} unexpectedly succeeded for {}", path.display()),
                Err(other) => {
                    panic!("{label} returned unexpected error for {}: {other}", path.display())
                }
            }
            assert!(
                !has_any_sidecar(path).unwrap(),
                "{label} created sidecar file(s) for {}",
                path.display()
            );
            assert_eq!(
                fs::read(path).unwrap(),
                bytes_before,
                "{label} mutated bytes of {}",
                path.display()
            );
        }
    }

    #[test]
    fn v11_create_new_reopen_rw_ro_and_validate_candidate_succeed() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("wing-photovault-v11.db");

        // Non-existent path must fail open/open_read_only/validate_candidate and never create a file.
        assert!(V11Database::open(&db_path).is_err());
        assert!(V11Database::open_read_only(&db_path).is_err());
        assert!(V11Database::validate_candidate(&db_path).is_err());
        assert!(!db_path.exists());

        // Explicit creation initializes canonical v11 with FK enabled and 22 tables.
        {
            let db = V11Database::create_new(&db_path).unwrap();
            assert_eq!(db.schema_version().unwrap(), V11_SCHEMA_VERSION);
            assert_eq!(db.catalog_generation().unwrap(), 1);
            assert!(db.integrity_check().unwrap().is_empty());
            assert!(db.foreign_key_check().unwrap().is_empty());
            let fk_on: i64 = db
                .conn()
                .pragma_query_value(None, "foreign_keys", |r| r.get(0))
                .unwrap();
            assert_eq!(fk_on, 1);
            let table_count: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(table_count, 22);
            checkpoint_and_close_v11(db);
        }

        // Reconnect in validate_candidate, RO, and RW modes.
        V11Database::validate_candidate(&db_path).unwrap();
        {
            let ro = V11Database::open_read_only(&db_path).unwrap();
            assert_eq!(ro.schema_version().unwrap(), V11_SCHEMA_VERSION);
            assert_eq!(ro.catalog_generation().unwrap(), 1);
        }
        {
            let rw = V11Database::open(&db_path).unwrap();
            assert_eq!(rw.schema_version().unwrap(), V11_SCHEMA_VERSION);
            let fk_on: i64 = rw
                .conn()
                .pragma_query_value(None, "foreign_keys", |r| r.get(0))
                .unwrap();
            assert_eq!(fk_on, 1);
            checkpoint_and_close_v11(rw);
        }

        // create_new must refuse overwriting an existing v11 DB and leave bytes untouched.
        let bytes_before = fs::read(&db_path).unwrap();
        assert!(matches!(
            V11Database::create_new(&db_path),
            Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&db_path).unwrap(), bytes_before);

        // create_new must refuse an existing 0-byte empty file and leave it empty.
        let empty_path = dir.path().join("existing-empty.db");
        fs::write(&empty_path, b"").unwrap();
        assert!(matches!(
            V11Database::create_new(&empty_path),
            Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert!(fs::read(&empty_path).unwrap().is_empty());

        // create_new must refuse when an orphaned -wal sidecar exists.
        let orphan_path = dir.path().join("orphan.db");
        fs::write(dir.path().join("orphan.db-wal"), b"stale").unwrap();
        assert!(matches!(
            V11Database::create_new(&orphan_path),
            Err(DbError::InvalidInput(_))
        ));
        assert!(!orphan_path.exists());

        // In-memory creation also works.
        let mem = V11Database::create_in_memory().unwrap();
        assert_eq!(mem.schema_version().unwrap(), V11_SCHEMA_VERSION);
    }

    #[test]
    fn d0_v10_opener_rejects_v11_db_without_mutating_input() {
        let dir = tempdir().unwrap();
        let v11_path = dir.path().join("canonical-v11.db");
        make_standalone_v11(&v11_path);
        let bytes_before = fs::read(&v11_path).unwrap();

        assert!(matches!(
            Database::open(&v11_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema v11")
        ));
        assert!(!has_any_sidecar(&v11_path).unwrap());
        assert_eq!(fs::read(&v11_path).unwrap(), bytes_before);

        assert!(matches!(
            Database::open_read_only(&v11_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema v11")
        ));
        assert!(!has_any_sidecar(&v11_path).unwrap());
        assert_eq!(fs::read(&v11_path).unwrap(), bytes_before);
    }

    #[test]
    fn v11_rejects_v10_with_migration_guidance_and_keeps_input_immutable() {
        let dir = tempdir().unwrap();
        let v10_wal = dir.path().join("v10-wal.db");
        let v10_snap = dir.path().join("v10-snapshot.db");
        {
            let db = Database::open(&v10_wal).unwrap();
            db.backup_to_snapshot(&v10_snap).unwrap();
        }
        // Checkpoint and close v10_wal to make it a closed standalone WAL file.
        {
            let conn = Connection::open(&v10_wal).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        for p in [&v10_wal, &v10_snap] {
            assert_v11_rejected_and_immutable(p, "wingpv-migrate");
            // Also verify the error mentions v10.
            let msg = V11Database::validate_candidate(p).unwrap_err().to_string();
            assert!(msg.contains("schema v10"), "unexpected v10 message: {msg}");
        }
    }

    #[test]
    fn v11_rejects_empty_corrupt_1003_unknown_and_inconsistent_dbs_immutably() {
        let dir = tempdir().unwrap();

        // 1. Existing 0-byte empty file must never be auto-initialized.
        let empty = dir.path().join("empty.db");
        fs::write(&empty, b"").unwrap();
        assert_v11_rejected_and_immutable(&empty, "empty or uninitialized");

        // 2. Corrupted / non-SQLite file fails closed without mutating or creating sidecars.
        let corrupt = dir.path().join("corrupt.db");
        let garbage = b"not a valid sqlite database file at all";
        fs::write(&corrupt, garbage).unwrap();
        assert!(V11Database::validate_candidate(&corrupt).is_err());
        assert!(V11Database::open(&corrupt).is_err());
        assert!(V11Database::open_read_only(&corrupt).is_err());
        assert_eq!(fs::read(&corrupt).unwrap(), garbage);
        assert!(!has_any_sidecar(&corrupt).unwrap());

        // 3. Prototype 1001..=1003 (DELETE & closed WAL) and unknown user_version.
        for wal_mode in [false, true] {
            let mode = if wal_mode { "wal" } else { "del" };
            for uv in [1001, 1002, 1003] {
                let p = dir.path().join(format!("proto_{uv}_{mode}.db"));
                let conn = Connection::open(&p).unwrap();
                conn.execute_batch(if wal_mode {
                    "PRAGMA journal_mode = WAL;"
                } else {
                    "PRAGMA journal_mode = DELETE;"
                })
                .unwrap();
                conn.execute_batch(&format!(
                    "CREATE TABLE storage_config(storage_key INTEGER PRIMARY KEY, id TEXT NOT NULL);
                     PRAGMA user_version = {uv};"
                ))
                .unwrap();
                if wal_mode {
                    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                        .unwrap();
                }
                drop(conn);
                assert_v11_rejected_and_immutable(&p, &format!("user_version={uv}"));
            }
        }
        for uv in [9, 10, 12, 99, -1] {
            let p = dir.path().join(format!("unknown_{uv}.db"));
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(&format!("CREATE TABLE t(x INTEGER); PRAGMA user_version = {uv};"))
                .unwrap();
            drop(conn);
            assert_v11_rejected_and_immutable(&p, &format!("user_version={uv}"));
        }

        // 4. Conflicting 3 generation indicators.
        let cases_indicators: &[(&str, &str, &str)] = &[
            (
                "empty_migrations",
                "DELETE FROM schema_migrations;",
                "schema_migrations: table is empty",
            ),
            (
                "multi_migrations",
                "INSERT INTO schema_migrations VALUES (10, 'v10', 0);",
                "expected a single (11, 'v11_initial') row",
            ),
            (
                "wrong_migration_name",
                "UPDATE schema_migrations SET name = 'v11_other';",
                "inconsistent schema_migrations row",
            ),
            (
                "missing_meta_version",
                "DELETE FROM catalog_meta WHERE key = 'schema_version';",
                "missing required catalog_meta entry 'schema_version'",
            ),
            (
                "wrong_meta_version",
                "UPDATE catalog_meta SET value = '10' WHERE key = 'schema_version';",
                "inconsistent catalog_meta schema_version",
            ),
            (
                "uv_zero_with_v11_tables",
                "PRAGMA user_version = 0;",
                "user_version=0 is not a v11 catalog",
            ),
        ];
        for (name, sql, expected) in cases_indicators {
            let p = dir.path().join(format!("ind_{name}.db"));
            make_standalone_v11(&p);
            mutate_v11_fixture(&p, sql);
            assert_v11_rejected_and_immutable(&p, expected);
        }

        // 5. Structural DDL / PRAGMA mismatches against docs/schema-v11.sql.
        let cases_structural: &[(&str, &str, &str)] = &[
            (
                "missing_table",
                "DROP TABLE journal_pending;",
                "missing required v11 table 'journal_pending'",
            ),
            (
                "extra_table",
                "CREATE TABLE rogue_table(id INTEGER PRIMARY KEY) STRICT;",
                "unexpected table 'rogue_table'",
            ),
            (
                "extra_view",
                "CREATE VIEW v_proto AS SELECT 1 AS x;",
                "unexpected view(s)",
            ),
            (
                "missing_index",
                "DROP INDEX journal_open;",
                "missing required v11 index 'journal_open'",
            ),
            (
                "extra_index",
                "CREATE INDEX idx_rogue ON hosts(name);",
                "unexpected index 'idx_rogue'",
            ),
            (
                "missing_trigger",
                "DROP TRIGGER keep_alias;",
                "missing required v11 trigger 'keep_alias'",
            ),
            (
                "non_strict_table",
                "DROP TABLE legacy_location;
                 CREATE TABLE legacy_location (
                     storage_key INTEGER PRIMARY KEY REFERENCES storage_config(storage_key),
                     root_path TEXT NOT NULL, status TEXT NOT NULL, last_seen_at INTEGER
                 );",
                "table DDL/constraint mismatch in v11 table 'legacy_location'",
            ),
        ];
        for (name, sql, expected) in cases_structural {
            let p = dir.path().join(format!("ddl_{name}.db"));
            make_standalone_v11(&p);
            mutate_v11_fixture(&p, sql);
            assert_v11_rejected_and_immutable(&p, expected);
        }
    }

    #[test]
    fn v11_respects_active_wal_for_valid_and_invalid_committed_state() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("active-wal-v11.db");
        make_standalone_v11(&db_path);

        // Hold a reader open so subsequent writes stay in -wal without checkpointing.
        let writer = Connection::open(&db_path).unwrap();
        let reader = Connection::open(&db_path).unwrap();
        let rtx = reader.unchecked_transaction().unwrap();
        let _: i64 = rtx
            .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
            .unwrap();

        // 1. Valid commit in WAL -> open_read_only / validate_candidate succeed and see the row.
        writer
            .execute(
                "INSERT INTO hosts(id, name, os, created_at, updated_at)
                 VALUES('h1', 'PC', 'windows', 1000, 1000)",
                [],
            )
            .unwrap();
        let wal_path = dir.path().join("active-wal-v11.db-wal");
        assert!(wal_path.exists(), "WAL should exist while reader holds tx");

        V11Database::validate_candidate(&db_path).unwrap();
        {
            let ro = V11Database::open_read_only(&db_path).unwrap();
            let count: i64 = ro
                .conn()
                .query_row("SELECT COUNT(*) FROM hosts WHERE id = 'h1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(count, 1);
        }

        // 2. Invalidating commit in WAL only (main DB still has schema_version='11')
        //    -> must be rejected (proving WAL is never ignored) without mutating main or WAL.
        writer
            .execute("DELETE FROM catalog_meta WHERE key = 'schema_version'", [])
            .unwrap();
        let main_before = fs::read(&db_path).unwrap();
        let wal_before = fs::read(&wal_path).unwrap();

        assert!(matches!(
            V11Database::validate_candidate(&db_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
        ));
        assert!(matches!(
            V11Database::open(&db_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
        ));
        assert!(matches!(
            V11Database::open_read_only(&db_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
        ));
        assert_eq!(fs::read(&db_path).unwrap(), main_before);
        assert_eq!(fs::read(&wal_path).unwrap(), wal_before);

        drop(rtx);
        drop(reader);
        drop(writer);
    }
}
