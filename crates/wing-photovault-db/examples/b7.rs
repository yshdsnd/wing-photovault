//! B7 catalog-only trial on a disposable copy of a closed v10 snapshot.
#[path = "support/video.rs"]
mod video;
use rusqlite::Connection;
use std::{path::Path, time::Instant};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn scalar(db: &Connection, sql: &str) -> Result<i64> {
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}

fn trial(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(include_str!("support/memberships.sql"))?;
    let start = Instant::now();
    tx.execute_batch(include_str!("support/retention.sql"))?;
    println!("backfill_ms,{}", start.elapsed().as_secs_f64() * 1000.);
    for kind in ["trash", "quarantine"] {
        let a = format!("{kind}_records");
        let b = format!("prior_{kind}");
        for (src, dst) in [(&a, &b), (&b, &a)] {
            if scalar(
                &tx,
                &format!("SELECT count(*) FROM (SELECT * FROM {src} EXCEPT SELECT * FROM {dst})"),
            )? != 0
            {
                return Err(format!("round trip failed: {src}").into());
            }
        }
    }
    if scalar(&tx, "SELECT count(*) FROM pragma_foreign_key_check")? != 0 {
        return Err("foreign key mismatch".into());
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<Connection> {
        let mut db = Connection::open_in_memory()?;
        wing_photovault_db::migrations::run_migrations(&mut db)?;
        db.execute_batch("PRAGMA foreign_keys=ON;
 INSERT INTO assets(id,created_at,updated_at) VALUES(1,'',''),(2,'','');
 INSERT INTO storages(id,root_path,media_type,tier,created_at,updated_at) VALUES('s','/','hdd','hot','','');
 INSERT INTO contents(id,hash_algo,hash_hex,byte_size,media_kind,format,created_at) VALUES
 (1,'x','a',10,'video','mov',''),(2,'x','b',10,'video','mov','');
 INSERT INTO files(id,storage_id,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,asset_id,content_id,role,presence,created_at,updated_at)
 VALUES(1,'s','p','n','n','mov',10,0,2,2,'original','present','','');
 INSERT INTO trash_records VALUES(1,1,1,1,'s','p','original','t','x','a',10,'',0,'trashed','',NULL,NULL,NULL);
 INSERT INTO quarantine_records VALUES(1,1,1,1,'s','p','original','q','x','a',10,'','trashed','',NULL);")?;
        Ok(db)
    }
    #[test]
    fn purge_preserves_replacement_and_original_owner() -> Result<()> {
        let mut db = fixture()?;
        trial(&mut db)?;
        assert_eq!(scalar(&db,"SELECT count(*) FROM restore_plan WHERE destination='blocked' AND observation='unknown'")?,1);
        db.execute_batch("UPDATE asset_contents SET asset_id=2 WHERE content_id=1")?;
        assert_eq!(scalar(&db, "SELECT asset_id FROM retained")?, 2);
        db.execute_batch(
            "UPDATE retention_history SET outcome='deleted',deleted='now' WHERE kind='trash'",
        )?;
        assert_eq!(scalar(&db, "SELECT count(*) FROM retained")?, 0);
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM retention_history WHERE source_asset=1"
            )?,
            2
        );
        assert_eq!(
            scalar(&db, "SELECT content_id FROM files WHERE presence='present'")?,
            2
        );
        Ok(())
    }
    #[test]
    fn distinguish_placeholder_from_live_copy_and_free_path() -> Result<()> {
        let mut db = fixture()?;
        db.execute_batch(
            "UPDATE files SET content_id=1,asset_id=1,role='trashed',presence='missing'",
        )?;
        trial(&mut db)?;
        for (change, expected) in [
            ("SELECT 1", "placeholder"),
            ("UPDATE files SET presence='present'", "blocked"),
            ("UPDATE files SET rel_path='elsewhere'", "unregistered"),
        ] {
            db.execute_batch(change)?;
            assert_eq!(
                db.query_row("SELECT destination FROM restore_plan", [], |r| r
                    .get::<_, String>(0))?,
                expected
            );
        }
        Ok(())
    }
    #[test]
    fn reject_inconsistent_backfill() -> Result<()> {
        for bad in [
            "UPDATE trash_records SET hash_hex='b'",
            "UPDATE quarantine_records SET status='quarantined', quarantine_path='t'",
        ] {
            let mut db = fixture()?;
            db.execute_batch(bad)?;
            assert!(trial(&mut db).is_err());
            assert_eq!(
                scalar(
                    &db,
                    "SELECT count(*) FROM sqlite_schema WHERE name='retention_history'"
                )?,
                0
            );
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected closed v10 snapshot")?;
    if !Path::new(&path).is_absolute() || Path::new(&format!("{path}-wal")).exists() {
        return Err("use a standalone snapshot".into());
    }
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("b7.db");
    std::fs::copy(path, &copy)?;
    if std::env::args().nth(2).as_deref() == Some("--verify-v2v") {
        video::prepare_video_trial(&copy)?;
    }
    let mut db = Connection::open(copy)?;
    db.execute_batch("PRAGMA foreign_keys=ON;")?;
    trial(&mut db)?;
    for (label,sql) in [
 ("history","SELECT count(*) FROM retention_history"),
 ("unknown","SELECT count(*) FROM retained WHERE observation='unknown'"),
 ("reused","SELECT count(*) FROM restore_plan p JOIN retention_history h USING(event_id) JOIN files f ON f.id=h.source_file AND f.storage_id=p.storage AND f.rel_path=p.original_path WHERE p.kind='trash' AND f.content_id<>p.content_id AND f.presence='present'"),
 ("missing","SELECT count(*) FROM files WHERE presence='missing' AND role NOT IN ('deleted','quarantined','trashed')")]{
 println!("{label},{}",scalar(&db,sql)?);
 }
    for sql in ["SELECT kind,destination,count(*) FROM restore_plan GROUP BY 1,2",
 "SELECT 'bytes',s.tbl_name,sum(d.pgsize) FROM dbstat d JOIN sqlite_schema s ON d.name=s.name WHERE d.aggregate=1 AND s.tbl_name IN ('retained','retention_history','trash_records','quarantine_records') GROUP BY 2"]{
 let mut stmt=db.prepare(sql)?;
 let mut rows=stmt.query([])?;
 while let Some(r)=rows.next()?{println!("{},{},{}",r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?);}
 }
    Ok(())
}
