//! Apply the B7–B9 layouts to the already checked B10-1 database.
use super::Result;
use rusqlite::Connection;

// Reuse the tested SQL, changing only declarations that differ in the packed layout.
fn packed(sql: &str, columns: &[&str]) -> Result<String> {
    let mut ddl = sql.replace(
        "REFERENCES storages(id)",
        "REFERENCES storage_config(storage_key)",
    );
    for col in columns {
        let old = format!("{col} TEXT");
        if !ddl.contains(&old) {
            return Err(format!("missing declaration {old}").into());
        }
        ddl = ddl.replace(&old, &format!("{col} INTEGER"));
    }
    Ok(ddl)
}
fn compare(db: &Connection, old: &str, new: &str) -> Result<()> {
    for (a, b) in [(old, new), (new, old)] {
        if db
            .prepare(&format!(
                "SELECT * FROM {a} EXCEPT SELECT * FROM {b} LIMIT 1"
            ))?
            .exists([])?
        {
            return Err(format!("migration mismatch: {a} vs {b}").into());
        }
    }
    let n: i64 = db.query_row(&format!("SELECT count(*) FROM {old}"), [], |r| r.get(0))?;
    println!("verified,{old},{n}");
    Ok(())
}
pub fn integrate(db: &Connection) -> Result<()> {
    db.execute_batch("PRAGMA journal_mode=DELETE;")?;
    let tx = db.unchecked_transaction()?;
    // Rename in place so SQLite also retargets files, scan_runs and storage_mounts.
    tx.execute_batch(
        "CREATE TEMP TABLE before_storage AS SELECT * FROM storages;
 ALTER TABLE storages RENAME TO storage_config;
 CREATE TABLE legacy_location (
 storage_key INTEGER PRIMARY KEY REFERENCES storage_config(storage_key),
 root_path TEXT NOT NULL,status TEXT NOT NULL,last_seen_at INTEGER);
 INSERT INTO legacy_location SELECT storage_key,root_path,status,last_seen_at FROM storage_config;
 ALTER TABLE storage_config ADD COLUMN retired INTEGER NOT NULL DEFAULT 0 CHECK(retired IN (0,1));
 UPDATE storage_config SET retired=(status='retired');
 ALTER TABLE storage_config DROP COLUMN root_path;
 ALTER TABLE storage_config DROP COLUMN status;
 ALTER TABLE storage_config DROP COLUMN last_seen_at;
 CREATE VIEW prior_storages AS
 SELECT id,storage_key,root_path,media_type,tier,volume_id,last_seen_at,created_at,updated_at,
 access_mode,backup_mode,status,failure_domain,priority,backup_domain
 FROM storage_config JOIN legacy_location USING(storage_key);
 CREATE TRIGGER stable_storage BEFORE UPDATE ON storage_config
 WHEN NEW.storage_key<>OLD.storage_key OR NEW.id<>OLD.id
 BEGIN SELECT RAISE(ABORT,'immutable storage identity'); END;
 CREATE TRIGGER retire_storage BEFORE DELETE ON storage_config
 BEGIN SELECT RAISE(ABORT,'retire storage instead'); END;
 CREATE TRIGGER prevent_storage_reuse BEFORE INSERT ON storage_config
 WHEN EXISTS(SELECT 1 FROM storage_config WHERE storage_key=NEW.storage_key AND id<>NEW.id)
 OR EXISTS(SELECT 1 FROM storage_config WHERE id=NEW.id AND storage_key<>NEW.storage_key)
 BEGIN SELECT RAISE(ABORT,'storage identity conflict'); END;",
    )?;
    compare(&tx, "before_storage", "prior_storages")?;
    let mount = include_str!("storage.sql")
        .split_once("CREATE TABLE mount_probe")
        .ok_or("missing mount SQL")?
        .1;
    let mount = packed(
        &format!("CREATE TABLE mount_probe{mount}"),
        &["storage_id", "checked_at"],
    )?;
    tx.execute_batch(
        &mount
            .replace("storage_config(id)", "storage_config(storage_key)")
            .replace("storage_id=OLD.id", "storage_id=OLD.storage_key")
            .replace("c.id=m.storage_id", "c.storage_key=m.storage_id"),
    )?;
    tx.execute_batch(&packed(
        include_str!("retention.sql"),
        &["storage", "entered", "expires", "restored", "deleted"],
    )?)?;
    tx.execute_batch(&packed(
        include_str!("journal.sql"),
        &[
            "src_storage_id",
            "dst_storage_id",
            "created_at",
            "updated_at",
        ],
    )?)?;
    for (old, new) in [
        ("trash_records", "prior_trash"),
        ("quarantine_records", "prior_quarantine"),
        ("operation_journal", "journal_history"),
        ("pending_source", "journal_pending"),
    ] {
        compare(&tx, old, new)?;
    }
    if tx.prepare("SELECT 1 FROM journal_pending")?.exists([])? {
        return Err("pending operations".into());
    }
    tx.execute_batch("CREATE TABLE legacy_sequence(kind TEXT PRIMARY KEY,seq INTEGER NOT NULL) WITHOUT ROWID;
 INSERT INTO legacy_sequence SELECT name,seq FROM sqlite_sequence WHERE name IN ('trash_records','quarantine_records');
 DROP TABLE trash_records;
 DROP TABLE quarantine_records;
 DROP TABLE operation_journal;
 ALTER TABLE schema_migrations RENAME COLUMN version TO source_version;
 PRAGMA user_version=1003;")?;
    for sql in ["SELECT (SELECT count(*) FROM mount_state)<>(SELECT count(*) FROM storage_mounts)",
 "SELECT (SELECT count(*) FROM restore_plan)<>(SELECT count(*) FROM retention_history WHERE outcome IS NULL)",
 "SELECT EXISTS(SELECT 1 FROM journal_review)","SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)"]{
 if tx.query_row(sql,[],|r|r.get::<_,bool>(0))?{return Err(format!("failed: {sql}").into());}
 }
    tx.commit()?;
    db.execute_batch("VACUUM")?;
    Ok(())
}
