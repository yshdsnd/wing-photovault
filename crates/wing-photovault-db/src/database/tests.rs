use super::*;
use crate::SCHEMA_VERSION;
use tempfile::tempdir;

fn checkpoint_and_close_catalog(db: Database) {
    db.conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(db);
}

fn make_standalone_catalog(path: &Path) {
    let db = Database::create_new(path).unwrap();
    checkpoint_and_close_catalog(db);
    assert!(
        !has_any_sidecar(path).unwrap(),
        "expected standalone fixture: {}",
        path.display()
    );
}

fn mutate_catalog_fixture(path: &Path, sql: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute_batch(sql).unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);
    assert!(!has_any_sidecar(path).unwrap());
}

fn assert_catalog_rejected_and_immutable(path: &Path, expected_substr: &str) {
    assert!(!has_any_sidecar(path).unwrap());
    let bytes_before = fs::read(path).unwrap();

    for (label, res) in [
        ("validate_candidate", Database::validate_candidate(path)),
        ("open", Database::open(path).map(|_| ())),
        ("open_read_only", Database::open_read_only(path).map(|_| ())),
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
                panic!(
                    "{label} returned unexpected error for {}: {other}",
                    path.display()
                )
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
fn catalog_create_new_reopen_rw_ro_and_validate_candidate_succeed() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("wing-photovault-catalog.db");

    // Non-existent path must fail open/open_read_only/validate_candidate and never create a file.
    assert!(Database::open(&db_path).is_err());
    assert!(Database::open_read_only(&db_path).is_err());
    assert!(Database::validate_candidate(&db_path).is_err());
    assert!(!db_path.exists());

    // Explicit creation initializes canonical with FK enabled and 22 tables.
    {
        let db = Database::create_new(&db_path).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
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
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND LOWER(name) NOT GLOB 'sqlite_*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 22);
        checkpoint_and_close_catalog(db);
    }

    // Reconnect in validate_candidate, RO, and RW modes.
    Database::validate_candidate(&db_path).unwrap();
    {
        let ro = Database::open_read_only(&db_path).unwrap();
        assert_eq!(ro.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(ro.catalog_generation().unwrap(), 1);
    }
    {
        let rw = Database::open(&db_path).unwrap();
        assert_eq!(rw.schema_version().unwrap(), SCHEMA_VERSION);
        let fk_on: i64 = rw
            .conn()
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(fk_on, 1);
        checkpoint_and_close_catalog(rw);
    }

    // create_new must refuse overwriting an existing DB and leave bytes untouched.
    let bytes_before = fs::read(&db_path).unwrap();
    assert!(matches!(
        Database::create_new(&db_path),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read(&db_path).unwrap(), bytes_before);

    // create_new must refuse an existing 0-byte empty file and leave it empty.
    let empty_path = dir.path().join("existing-empty.db");
    fs::write(&empty_path, b"").unwrap();
    assert!(matches!(
        Database::create_new(&empty_path),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(fs::read(&empty_path).unwrap().is_empty());

    // create_new must refuse when an orphaned -wal sidecar exists.
    let orphan_path = dir.path().join("orphan.db");
    fs::write(dir.path().join("orphan.db-wal"), b"stale").unwrap();
    assert!(matches!(
        Database::create_new(&orphan_path),
        Err(DbError::InvalidInput(_))
    ));
    assert!(!orphan_path.exists());

    // In-memory creation also works.
    let mem = Database::open_in_memory().unwrap();
    assert_eq!(mem.schema_version().unwrap(), SCHEMA_VERSION);
}

#[test]
fn catalog_rejects_v10_and_keeps_input_immutable() {
    let dir = tempdir().unwrap();
    for mode in ["WAL", "DELETE"] {
        let path = dir.path().join(format!("legacy-{mode}.db"));
        let p = &path;
        let conn = Connection::open(p).unwrap();
        conn.pragma_update(None, "journal_mode", mode).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);
                                INSERT INTO schema_migrations VALUES (10);",
        )
        .unwrap();
        drop(conn);
        assert_catalog_rejected_and_immutable(p, "schema v10");
        let before = std::fs::read(p).unwrap();
        for result in [
            Database::open_preview(p).map(drop),
            Database::validate_restore_source(p),
        ] {
            assert!(result.unwrap_err().to_string().contains("schema v10"));
            assert_eq!(std::fs::read(p).unwrap(), before);
        }
        // Also verify the error mentions v10.
        let msg = Database::validate_candidate(p).unwrap_err().to_string();
        assert!(msg.contains("schema v10"), "unexpected v10 message: {msg}");
    }
}

#[test]
fn catalog_rejects_empty_corrupt_1003_unknown_and_inconsistent_dbs_immutably() {
    let dir = tempdir().unwrap();

    // 1. Existing 0-byte empty file must never be auto-initialized.
    let empty = dir.path().join("empty.db");
    fs::write(&empty, b"").unwrap();
    assert_catalog_rejected_and_immutable(&empty, "empty or uninitialized");

    // 2. Corrupted / non-SQLite file fails closed without mutating or creating sidecars.
    let corrupt = dir.path().join("corrupt.db");
    let garbage = b"not a valid sqlite database file at all";
    fs::write(&corrupt, garbage).unwrap();
    assert!(Database::validate_candidate(&corrupt).is_err());
    assert!(Database::open(&corrupt).is_err());
    assert!(Database::open_read_only(&corrupt).is_err());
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
            assert_catalog_rejected_and_immutable(&p, &format!("user_version={uv}"));
        }
    }
    for uv in [9, 10, 12, 99, -1] {
        let p = dir.path().join(format!("unknown_{uv}.db"));
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE t(x INTEGER); PRAGMA user_version = {uv};"
        ))
        .unwrap();
        drop(conn);
        assert_catalog_rejected_and_immutable(&p, &format!("user_version={uv}"));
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
            "UPDATE schema_migrations SET name = 'catalog_other';",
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
            "uv_zero_with_catalog_tables",
            "PRAGMA user_version = 0;",
            "user_version=0 is not a supported catalog",
        ),
    ];
    for (name, sql, expected) in cases_indicators {
        let p = dir.path().join(format!("ind_{name}.db"));
        make_standalone_catalog(&p);
        mutate_catalog_fixture(&p, sql);
        assert_catalog_rejected_and_immutable(&p, expected);
    }

    // 5. Structural DDL / PRAGMA mismatches against crates/wing-photovault-db/src/schema.sql.
    let cases_structural: &[(&str, &str, &str)] = &[
        (
            "missing_table",
            "DROP TABLE journal_pending;",
            "missing required table 'journal_pending'",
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
            "missing required index 'journal_open'",
        ),
        (
            "extra_index",
            "CREATE INDEX idx_rogue ON hosts(name);",
            "unexpected index 'idx_rogue'",
        ),
        (
            "missing_trigger",
            "DROP TRIGGER keep_alias;",
            "missing required trigger 'keep_alias'",
        ),
        (
            "non_strict_table",
            "DROP TABLE legacy_location;
                 CREATE TABLE legacy_location (
                     storage_key INTEGER PRIMARY KEY REFERENCES storage_config(storage_key),
                     root_path TEXT NOT NULL, status TEXT NOT NULL, last_seen_at INTEGER
                 );",
            "table DDL/constraint mismatch in table 'legacy_location'",
        ),
    ];
    for (name, sql, expected) in cases_structural {
        let p = dir.path().join(format!("ddl_{name}.db"));
        make_standalone_catalog(&p);
        mutate_catalog_fixture(&p, sql);
        assert_catalog_rejected_and_immutable(&p, expected);
    }
}

#[test]
fn catalog_respects_active_wal_for_valid_and_invalid_committed_state() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("active-wal-catalog.db");
    make_standalone_catalog(&db_path);

    // Hold a reader open so subsequent writes stay in -wal without checkpointing.
    let writer = Connection::open(&db_path).unwrap();
    let reader = Connection::open(&db_path).unwrap();
    let rtx = reader.unchecked_transaction().unwrap();
    let _: i64 = rtx
        .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
        .unwrap();

    // 1. Valid commit in WAL -> live `open_read_only` succeeds and sees the committed row,
    //    while strict zero-mutation `validate_candidate` refuses sidecar-bearing files.
    writer
        .execute(
            "INSERT INTO hosts(id, name, os, created_at, updated_at)
                 VALUES('h1', 'PC', 'windows', 1000, 1000)",
            [],
        )
        .unwrap();
    let wal_path = dir.path().join("active-wal-catalog.db-wal");
    assert!(wal_path.exists(), "WAL should exist while reader holds tx");

    assert!(matches!(
        Database::validate_candidate(&db_path),
        Err(DbError::InvalidInput(ref m)) if m.contains("WAL sidecars")
    ));
    {
        let ro = Database::open_read_only(&db_path).unwrap();
        let count: i64 = ro
            .conn()
            .query_row("SELECT COUNT(*) FROM hosts WHERE id = 'h1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    // 2. Invalidating commit in WAL only (main DB still has schema_version='11')
    //    -> live `open` / `open_read_only` reject with UnsupportedSchema (proving WAL is
    //    never ignored) without mutating main or WAL; `validate_candidate` also rejects.
    writer
        .execute("DELETE FROM catalog_meta WHERE key = 'schema_version'", [])
        .unwrap();
    let main_before = fs::read(&db_path).unwrap();
    let wal_before = fs::read(&wal_path).unwrap();

    assert!(matches!(
        Database::validate_candidate(&db_path),
        Err(DbError::InvalidInput(ref m)) if m.contains("WAL sidecars")
    ));
    assert!(matches!(
        Database::open(&db_path),
        Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
    ));
    assert!(matches!(
        Database::open_read_only(&db_path),
        Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
    ));
    assert_eq!(fs::read(&db_path).unwrap(), main_before);
    assert_eq!(fs::read(&wal_path).unwrap(), wal_before);

    drop(rtx);
    drop(reader);
    drop(writer);
}

fn list_dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn review_item1_open_read_only_and_orphaned_wal_create_no_sidecars() {
    // Case A: Closed WAL-mode DB inspected via validate_candidate() and
    // open_snapshot_read_only() must NEVER create -wal/-shm either while open or after closing.
    let dir_a = tempdir().unwrap();
    let db_a = dir_a.path().join("closed-wal-catalog.db");
    make_standalone_catalog(&db_a);
    let entries_before_a = list_dir_names(dir_a.path());
    let bytes_before_a = fs::read(&db_a).unwrap();

    Database::validate_candidate(&db_a).unwrap();
    assert_eq!(list_dir_names(dir_a.path()), entries_before_a);
    assert_eq!(fs::read(&db_a).unwrap(), bytes_before_a);

    {
        let snap_ro = Database::open_snapshot_read_only(&db_a).unwrap();
        assert_eq!(snap_ro.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(snap_ro.catalog_generation().unwrap(), 1);
        // Crucial: check directory contents WHILE `snap_ro` is open!
        assert_eq!(
            list_dir_names(dir_a.path()),
            entries_before_a,
            "open_snapshot_read_only must not create -wal/-shm while open"
        );
        assert_eq!(fs::read(&db_a).unwrap(), bytes_before_a);
    }
    assert_eq!(list_dir_names(dir_a.path()), entries_before_a);
    assert_eq!(fs::read(&db_a).unwrap(), bytes_before_a);

    // Case B: Invalid DB (missing schema_version) + empty orphaned `-wal` (no `-shm`):
    // validate_candidate / open_read_only / open must reject BEFORE opening SQLite
    // and must NOT create `-shm` or modify existing files.
    let dir_b = tempdir().unwrap();
    let db_b = dir_b.path().join("orphan-wal.db");
    make_standalone_catalog(&db_b);
    mutate_catalog_fixture(
        &db_b,
        "DELETE FROM catalog_meta WHERE key = 'schema_version';",
    );
    let wal_b = dir_b.path().join("orphan-wal.db-wal");
    fs::write(&wal_b, b"").unwrap();

    let entries_before_b = list_dir_names(dir_b.path());
    let db_bytes_before_b = fs::read(&db_b).unwrap();
    let wal_bytes_before_b = fs::read(&wal_b).unwrap();

    assert!(matches!(
        Database::validate_candidate(&db_b),
        Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-wal'")
    ));
    assert!(matches!(
        Database::open_read_only(&db_b),
        Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-wal'")
    ));
    assert!(matches!(
        Database::open(&db_b),
        Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-wal'")
    ));
    assert_eq!(
        list_dir_names(dir_b.path()),
        entries_before_b,
        "rejection with orphaned -wal must not create -shm"
    );
    assert_eq!(fs::read(&db_b).unwrap(), db_bytes_before_b);
    assert_eq!(fs::read(&wal_b).unwrap(), wal_bytes_before_b);

    // Case C: Orphaned `-shm` without `-wal`, and `-journal` present -> rejected with zero changes.
    fs::remove_file(&wal_b).unwrap();
    let shm_b = dir_b.path().join("orphan-wal.db-shm");
    fs::write(&shm_b, b"").unwrap();
    let entries_shm = list_dir_names(dir_b.path());
    assert!(matches!(
        Database::validate_candidate(&db_b),
        Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-shm'")
    ));
    assert_eq!(list_dir_names(dir_b.path()), entries_shm);

    fs::remove_file(&shm_b).unwrap();
    let journal_b = dir_b.path().join("orphan-wal.db-journal");
    fs::write(&journal_b, b"").unwrap();
    let entries_journal = list_dir_names(dir_b.path());
    assert!(matches!(
        Database::validate_candidate(&db_b),
        Err(DbError::InvalidInput(ref m)) if m.contains("-journal")
    ));
    assert_eq!(list_dir_names(dir_b.path()), entries_journal);
}

#[test]
fn review_item2_sqlite_prefix_like_wildcard_bypass_is_rejected() {
    let dir = tempdir().unwrap();

    // `sqliteXextra` view must NOT be treated as an internal `sqlite_*` object.
    let p_view = dir.path().join("sqliteXextra_view.db");
    make_standalone_catalog(&p_view);
    mutate_catalog_fixture(&p_view, "CREATE VIEW sqliteXextra AS SELECT 1;");
    assert_catalog_rejected_and_immutable(&p_view, "unexpected view(s)");

    // Same check for a table whose name matches `sqlite_%` via LIKE wildcard `_`.
    let p_tbl = dir.path().join("sqliteXextra_table.db");
    make_standalone_catalog(&p_tbl);
    mutate_catalog_fixture(
        &p_tbl,
        "CREATE TABLE sqliteXextra(id INTEGER PRIMARY KEY) STRICT;",
    );
    assert_catalog_rejected_and_immutable(&p_tbl, "unexpected table 'sqliteXextra'");
}

#[test]
fn review_item3_catalog_generation_rejects_corrupt_missing_zero_negative_and_overflow() {
    // 1. Direct method validation on an in-memory DB.
    let db = Database::open_in_memory().unwrap();
    assert_eq!(db.catalog_generation().unwrap(), 1);

    for (raw, expected) in [("42", 42i64), ("9223372036854775807", i64::MAX)] {
        db.conn()
            .execute(
                "UPDATE catalog_meta SET value = ?1 WHERE key = 'catalog_generation'",
                [raw],
            )
            .unwrap();
        assert_eq!(db.catalog_generation().unwrap(), expected);
    }

    // Invalid values: non-numeric, zero, leading zero, negative, whitespace, overflow.
    for (bad, expected_substr) in [
        ("bad", "invalid catalog_meta catalog_generation"),
        ("", "invalid catalog_meta catalog_generation"),
        ("0", "must be >= 1, 0 is not allowed"),
        ("01", "invalid catalog_meta catalog_generation"),
        ("-1", "invalid catalog_meta catalog_generation"),
        (" 1 ", "invalid catalog_meta catalog_generation"),
        ("9223372036854775808", "overflows signed 64-bit integer"),
    ] {
        db.conn()
            .execute(
                "UPDATE catalog_meta SET value = ?1 WHERE key = 'catalog_generation'",
                [bad],
            )
            .unwrap();
        match db.catalog_generation() {
            Err(DbError::UnsupportedSchema(msg)) => assert!(
                msg.contains(expected_substr),
                "catalog_generation('{bad}') error '{msg}' did not contain '{expected_substr}'"
            ),
            other => panic!("expected UnsupportedSchema for '{bad}', got {other:?}"),
        }
    }

    // Missing row.
    db.conn()
        .execute(
            "DELETE FROM catalog_meta WHERE key = 'catalog_generation'",
            [],
        )
        .unwrap();
    assert!(matches!(
        db.catalog_generation(),
        Err(DbError::UnsupportedSchema(ref m)) if m.contains("missing required catalog_meta entry 'catalog_generation'")
    ));

    // 2. Standalone file validation also rejects corrupted/missing catalog_generation immutably.
    let dir = tempdir().unwrap();
    for (label, sql, expected_substr) in [
        (
            "bad",
            "UPDATE catalog_meta SET value = 'bad' WHERE key = 'catalog_generation';",
            "invalid catalog_meta catalog_generation",
        ),
        (
            "zero",
            "UPDATE catalog_meta SET value = '0' WHERE key = 'catalog_generation';",
            "0 is not allowed",
        ),
        (
            "negative",
            "UPDATE catalog_meta SET value = '-5' WHERE key = 'catalog_generation';",
            "invalid catalog_meta catalog_generation",
        ),
        (
            "overflow",
            "UPDATE catalog_meta SET value = '9223372036854775808' WHERE key = 'catalog_generation';",
            "overflows signed 64-bit integer",
        ),
        (
            "missing",
            "DELETE FROM catalog_meta WHERE key = 'catalog_generation';",
            "missing required catalog_meta entry 'catalog_generation'",
        ),
    ] {
        let p = dir.path().join(format!("gen_{label}.db"));
        make_standalone_catalog(&p);
        mutate_catalog_fixture(&p, sql);
        assert_catalog_rejected_and_immutable(&p, expected_substr);
    }
}

#[test]
fn review_item4_staging_cleanup_verifies_ownership_and_preserves_unowned_file() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("target.db");

    // 1. Owned staging file is removed cleanly when identity matches.
    let (staging_ok, id_ok) = create_exclusive_staging_file(&target).unwrap();
    assert!(staging_ok.exists());
    cleanup_owned_staging_file(&staging_ok, &id_ok).unwrap();
    assert!(!staging_ok.exists());

    // 2. When ownership cannot be verified (None), file is preserved and error is reported.
    let unknown_file = dir.path().join("unknown-staging.tmp");
    fs::write(&unknown_file, b"keep-me").unwrap();
    let err = cleanup_owned_staging_file(&unknown_file, &None).unwrap_err();
    assert!(
        err.contains("preserved for safety"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(&unknown_file).unwrap(), b"keep-me");

    // 3. When identity does not match (simulated concurrent replacement), file is preserved.
    let replaced = dir.path().join("replaced-staging.tmp");
    fs::write(&replaced, b"new-owner-data").unwrap();
    #[cfg(unix)]
    let wrong_id = Some(FileIdentity { dev: 0, ino: 0 });
    #[cfg(windows)]
    let wrong_id = Some(FileIdentity {
        volume_serial_number: 0,
        file_index: 0,
    });
    #[cfg(not(any(unix, windows)))]
    let wrong_id = Some(FileIdentity { created: None });

    let err2 = cleanup_owned_staging_file(&replaced, &wrong_id).unwrap_err();
    assert!(
        err2.contains("identity changed") && err2.contains("preserving"),
        "unexpected error: {err2}"
    );
    assert_eq!(fs::read(&replaced).unwrap(), b"new-owner-data");
}

#[test]
fn rereview_a_open_read_only_sees_subsequent_commits_and_enforces_query_only() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("live-ro-catalog.db");
    make_standalone_catalog(&db_path);

    // 1. Open live read-only connection when no sidecars exist yet.
    let ro = Database::open_read_only(&db_path).unwrap();
    assert_eq!(ro.catalog_generation().unwrap(), 1);

    // 2. Live read-only connection must refuse writes (dry-run / query_only purity).
    assert!(ro
        .conn()
        .execute(
            "UPDATE catalog_meta SET value = '99' WHERE key = 'catalog_generation'",
            [],
        )
        .is_err());

    // 3. Another RW connection commits catalog_generation 1 -> 2.
    let rw = Database::open(&db_path).unwrap();
    rw.conn()
        .execute(
            "UPDATE catalog_meta SET value = '2' WHERE key = 'catalog_generation'",
            [],
        )
        .unwrap();

    // 4. Existing `ro` connection (no held read tx) MUST observe the committed update.
    assert_eq!(ro.catalog_generation().unwrap(), 2);
    let ro2 = Database::open_read_only(&db_path).unwrap();
    assert_eq!(ro2.catalog_generation().unwrap(), 2);

    // 5. While active WAL sidecars exist, `open_snapshot_read_only` refuses (immutable is
    //    reserved for closed standalone snapshots only).
    assert!(matches!(
        Database::open_snapshot_read_only(&db_path),
        Err(DbError::InvalidInput(ref m)) if m.contains("WAL sidecars")
    ));

    drop(ro2);
    drop(ro);
    drop(rw);
}

#[test]
fn rereview_b_empty_or_uninitialized_wal_and_shm_rejected_without_mutating_shm() {
    let dir = tempdir().unwrap();

    for (label, corrupt_schema, shm_seed) in [
        ("valid_zero_shm", false, Vec::<u8>::new()),
        ("invalid_zero_shm", true, Vec::<u8>::new()),
        ("valid_zeroed_32k_shm", false, vec![0u8; 32_768]),
    ] {
        let sub = dir.path().join(label);
        fs::create_dir_all(&sub).unwrap();
        let db_path = sub.join("catalog.db");
        make_standalone_catalog(&db_path);
        if corrupt_schema {
            mutate_catalog_fixture(
                &db_path,
                "DELETE FROM catalog_meta WHERE key = 'schema_version';",
            );
        }

        let wal_path = sub.join("catalog.db-wal");
        let shm_path = sub.join("catalog.db-shm");
        fs::write(&wal_path, b"").unwrap();
        fs::write(&shm_path, &shm_seed).unwrap();

        let entries_before = list_dir_names(&sub);
        let db_before = fs::read(&db_path).unwrap();
        let wal_before = fs::read(&wal_path).unwrap();
        let shm_before = fs::read(&shm_path).unwrap();

        assert!(matches!(
            Database::validate_candidate(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
        ));
        assert!(matches!(
            Database::open_read_only(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
        ));
        assert!(matches!(
            Database::open(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
        ));
        assert!(matches!(
            Database::open_snapshot_read_only(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
        ));

        assert_eq!(list_dir_names(&sub), entries_before);
        assert_eq!(fs::read(&db_path).unwrap(), db_before);
        assert_eq!(fs::read(&wal_path).unwrap(), wal_before);
        assert_eq!(
            fs::read(&shm_path).unwrap(),
            shm_before,
            "'-shm' was mutated (e.g. expanded 0 -> 32768) for case {label}"
        );
    }
}

#[test]
fn rereview2_truncated_or_copied_wal_shm_rejected_without_mutating_shm() {
    let dir = tempdir().unwrap();
    let src_db = dir.path().join("src.db");
    make_standalone_catalog(&src_db);

    // Hold an active connection that commits `DELETE FROM catalog_meta WHERE key='schema_version'`
    // into WAL without checkpointing.
    let writer = Connection::open(&src_db).unwrap();
    let reader = Connection::open(&src_db).unwrap();
    let rtx = reader.unchecked_transaction().unwrap();
    let _: i64 = rtx
        .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
        .unwrap();
    writer
        .execute("DELETE FROM catalog_meta WHERE key = 'schema_version'", [])
        .unwrap();

    let src_wal = sidecar_path(&src_db, "-wal");
    let src_shm = sidecar_path(&src_db, "-shm");
    let full_wal_bytes = fs::read(&src_wal).unwrap();
    let full_shm_bytes = fs::read(&src_shm).unwrap();
    let full_db_bytes = fs::read(&src_db).unwrap();
    assert!(
        full_wal_bytes.len() > 32,
        "expected committed WAL frames, got {} bytes",
        full_wal_bytes.len()
    );

    // Live source DB is rejected by live `open_read_only` due to deleted schema_version in WAL.
    assert!(matches!(
        Database::open_read_only(&src_db),
        Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
    ));

    // Replicate the exact 3 copied cases (no open connection on copies):
    // 1) full WAL unchanged
    // 2) WAL truncated by 1 byte at the end
    // 3) WAL truncated to 32-byte header only
    let cases: &[(&str, &[u8], bool)] = &[
        ("full_wal", &full_wal_bytes, false),
        (
            "truncated_minus_1",
            &full_wal_bytes[..full_wal_bytes.len() - 1],
            true,
        ),
        ("header_only_32", &full_wal_bytes[..32], true),
    ];

    for &(label, wal_slice, is_truncated) in cases {
        let sub = dir.path().join(label);
        fs::create_dir_all(&sub).unwrap();
        let copy_db = sub.join("copy.db");
        let copy_wal = sidecar_path(&copy_db, "-wal");
        let copy_shm = sidecar_path(&copy_db, "-shm");

        fs::write(&copy_db, &full_db_bytes).unwrap();
        fs::write(&copy_wal, wal_slice).unwrap();
        fs::write(&copy_shm, &full_shm_bytes).unwrap();

        let entries_before = list_dir_names(&sub);

        // 1) `validate_candidate` MUST reject all 3 cases AND leave db, -wal, -shm 100% unchanged!
        let res = Database::validate_candidate(&copy_db);
        assert!(
            res.is_err(),
            "validate_candidate unexpectedly succeeded for {label}"
        );
        assert_eq!(list_dir_names(&sub), entries_before);
        assert_eq!(fs::read(&copy_db).unwrap(), full_db_bytes);
        assert_eq!(fs::read(&copy_wal).unwrap(), wal_slice);
        assert_eq!(
            fs::read(&copy_shm).unwrap(),
            full_shm_bytes,
            "validate_candidate mutated '-shm' bytes for {label}"
        );

        // 2) For the 2 truncated WAL cases, `open_read_only` and `open` MUST also reject
        //    BEFORE calling SQLite, leaving db, -wal, and -shm 100% unchanged!
        if is_truncated {
            assert!(matches!(
                Database::open_read_only(&copy_db),
                Err(DbError::InvalidInput(ref m)) if m.contains("truncated")
            ));
            assert!(matches!(
                Database::open(&copy_db),
                Err(DbError::InvalidInput(ref m)) if m.contains("truncated")
            ));
            assert_eq!(list_dir_names(&sub), entries_before);
            assert_eq!(fs::read(&copy_db).unwrap(), full_db_bytes);
            assert_eq!(fs::read(&copy_wal).unwrap(), wal_slice);
            assert_eq!(
                fs::read(&copy_shm).unwrap(),
                full_shm_bytes,
                "open/open_read_only mutated '-shm' bytes for truncated case {label}"
            );
        }
    }

    drop(rtx);
    drop(reader);
    drop(writer);
}

#[test]
fn concurrent_wal_writer_and_read_only_open_succeed_without_spurious_sidecar_errors() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent-wal.db");
    make_standalone_catalog(&db_path);

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_w = std::sync::Arc::clone(&stop);
    let writer_path = db_path.clone();
    let writer = std::thread::spawn(move || {
        for i in 0..40 {
            let db = Database::open(&writer_path).expect("concurrent writer open");
            db.conn()
                .execute(
                    "INSERT INTO hosts(id, name, os, created_at, updated_at)
                     VALUES (?1, ?2, 'windows', ?3, ?3)",
                    rusqlite::params![format!("h-{i}"), format!("PC-{i}"), 1000 + i],
                )
                .expect("concurrent writer insert");
            if i % 5 == 0 {
                let _ = db.conn().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
            drop(db);
        }
        stop_w.store(true, std::sync::atomic::Ordering::Release);
    });

    let mut reads = 0usize;
    while !stop.load(std::sync::atomic::Ordering::Acquire) || reads < 10 {
        let ro = Database::open_read_only(&db_path).expect("concurrent open_read_only");
        assert_eq!(ro.schema_version().unwrap(), SCHEMA_VERSION);
        drop(ro);

        let prev = Database::open_preview(&db_path).expect("concurrent open_preview");
        assert_eq!(prev.schema_version().unwrap(), SCHEMA_VERSION);
        drop(prev);

        reads += 1;
    }

    writer.join().expect("writer thread panicked");
}
