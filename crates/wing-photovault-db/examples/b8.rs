//! B8: host-local storage observations on a disposable v10 snapshot.
use rusqlite::Connection;
use std::path::Path;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn count(db: &Connection, sql: &str) -> Result<i64> {
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}
fn trial(db: &mut Connection) -> Result<()> {
    db.execute_batch("PRAGMA foreign_keys=ON")?;
    let tx = db.transaction()?;
    tx.execute_batch(include_str!("support/storage.sql"))?;
    for sql in [
 "SELECT count(*) FROM (SELECT * FROM storages EXCEPT SELECT * FROM prior_storages)",
 "SELECT count(*) FROM (SELECT * FROM prior_storages EXCEPT SELECT * FROM storages)",
 "SELECT count(*) FROM pragma_foreign_key_check",
 "SELECT count(*) FROM storage_mounts WHERE (storage_id,host_id) NOT IN (SELECT storage_id,host_id FROM mount_state)"
 ]{
 if count(&tx,sql)?!=0{return Err(format!("validation failed: {sql}").into());}
 }
    tx.commit()?;
    Ok(())
}
fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected closed v10 snapshot")?;
    if !Path::new(&path).is_absolute() || Path::new(&format!("{path}-wal")).exists() {
        return Err("use a standalone snapshot".into());
    }
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("b8.db");
    std::fs::copy(path, &copy)?;
    let mut db = Connection::open(copy)?;
    trial(&mut db)?;
    for (label,sql) in [
 ("hosts","SELECT count(*) FROM hosts"),
 ("config","SELECT count(*) FROM storage_config"),
 ("online_before","SELECT count(*) FROM legacy_location WHERE status='online'"),
 ("no_marker_config","SELECT count(*) FROM storage_config WHERE nullif(trim(volume_id),'') IS NULL"),
 ("unknown","SELECT count(*) FROM mount_state WHERE identity_state='unknown'"),
 ("different_paths","SELECT count(*) FROM mount_state m JOIN legacy_location l ON m.storage_id=l.id WHERE m.root_path<>l.root_path"),
 ("unmapped","SELECT count(*) FROM storage_config c WHERE NOT EXISTS(SELECT 1 FROM storage_mounts WHERE storage_id=c.id)"),
 ("files","SELECT count(*) FROM files"),
 ("unresolved_files","SELECT count(*) FROM files f WHERE NOT EXISTS(SELECT 1 FROM mount_state m WHERE m.storage_id=f.storage_id)"),
 ("held_unknown","SELECT count(*) FROM (SELECT orig_storage_id FROM trash_records WHERE status='trashed' UNION ALL SELECT orig_storage_id FROM quarantine_records WHERE status='quarantined') h WHERE EXISTS(SELECT 1 FROM mount_state m WHERE m.storage_id=h.orig_storage_id AND identity_state='unknown')"),
 ("old_bytes","SELECT sum(pgsize) FROM dbstat WHERE aggregate=1 AND name IN (SELECT name FROM sqlite_schema WHERE tbl_name='storages')"),
 ("new_bytes","SELECT sum(pgsize) FROM dbstat WHERE aggregate=1 AND name IN ('storage_config','legacy_location','mount_probe')")]{
 println!("{label},{}",count(&db,sql)?);
 }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<Connection> {
        let mut db = Connection::open_in_memory()?;
        wing_photovault_db::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO hosts VALUES('a','a','windows','',''),('b','b','linux','','');
 INSERT INTO storages(id,root_path,media_type,tier,volume_id,created_at,updated_at) VALUES('s','old','hdd','hot','v','',''),('u','no-host','ssd','hot',NULL,'','');
 INSERT INTO storage_mounts VALUES('s','a','X:','',''),('s','b','/mnt','','');")?;
        trial(&mut db)?;
        Ok(db)
    }
    fn state(db: &Connection, host: &str) -> Result<String> {
        Ok(db.query_row(
            "SELECT identity_state FROM mount_state WHERE storage_id='s' AND host_id=?",
            [host],
            |r| r.get(0),
        )?)
    }
    #[test]
    fn isolate_hosts_and_invalidate_remount() -> Result<()> {
        let db = fixture()?;
        assert_eq!(
            count(&db, "SELECT count(*) FROM mount_state WHERE storage_id='u'")?,
            0
        );
        assert_eq!(state(&db, "a")?, "unknown");
        db.execute_batch("INSERT INTO mount_probe VALUES('s','a','1','now','online','v'),('s','b','2','now','offline',NULL)")?;
        assert_eq!(state(&db, "a")?, "verified");
        assert_eq!(state(&db, "b")?, "offline");
        assert_eq!(count(&db,"SELECT count(*) FROM mount_state WHERE host_id='a' AND probe_id='2' AND identity_state='verified'")?,0);
        db.execute_batch("UPDATE storage_mounts SET root_path='Y:' WHERE host_id='a'")?;
        assert_eq!(state(&db, "a")?, "unknown");
        assert_eq!(state(&db, "b")?, "offline");
        Ok(())
    }
    #[test]
    fn identity_and_lifecycle() -> Result<()> {
        let db = fixture()?;
        db.execute_batch("INSERT INTO mount_probe VALUES('s','a','1','now','online',NULL)")?;
        assert_eq!(state(&db, "a")?, "missing_marker");
        db.execute_batch("UPDATE mount_probe SET detected_id='other'")?;
        assert_eq!(state(&db, "a")?, "mismatch");
        db.execute_batch("UPDATE storage_config SET volume_id=NULL")?;
        assert_eq!(state(&db, "a")?, "unknown");
        db.execute_batch("INSERT INTO mount_probe VALUES('s','a','2','now','online','v')")?;
        assert_eq!(state(&db, "a")?, "unconstrained");
        db.execute_batch("UPDATE storage_config SET retired=1")?;
        assert_eq!(state(&db, "a")?, "retired");
        db.execute_batch("UPDATE storage_config SET retired=0")?;
        assert_eq!(state(&db, "a")?, "unknown");
        Ok(())
    }
}
