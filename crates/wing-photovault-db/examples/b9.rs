//! B9: journal migration and read-only recovery evidence on a disposable copy.
use rusqlite::Connection;
use std::{path::Path, time::Instant};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const PRED: &str = "state NOT IN ('committed','failed','rolled_back','resolved','ignored')";
fn count(db: &Connection, sql: &str) -> Result<i64> {
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}
fn trial(db: &mut Connection) -> Result<()> {
    db.execute_batch("PRAGMA foreign_keys=ON")?;
    let tx = db.transaction()?;
    tx.execute_batch(include_str!("support/journal.sql"))?;
    for (a, b) in [
        ("operation_journal", "journal_history"),
        ("pending_source", "journal_pending"),
    ] {
        for (x, y) in [(a, b), (b, a)] {
            if count(
                &tx,
                &format!("SELECT count(*) FROM (SELECT * FROM {x} EXCEPT SELECT * FROM {y})"),
            )? != 0
            {
                return Err("journal mismatch".into());
            }
        }
    }
    if count(&tx, "SELECT count(*) FROM pragma_foreign_key_check")? != 0 {
        return Err("invalid references".into());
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
        db.execute_batch("INSERT INTO storages(id,root_path,media_type,tier,created_at,updated_at) VALUES('s','/','hdd','hot','','');
 INSERT INTO contents(id,hash_algo,hash_hex,byte_size,media_kind,format,created_at) VALUES(1,'x','a',10,'video','mov','');
 INSERT INTO files(id,storage_id,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,content_id,role,presence,created_at,updated_at)
 VALUES(1,'s','p','n','n','mov',10,0,1,'original','present','','');
 INSERT INTO operation_journal(op_group_id,op_type,state,file_id,dst_storage_id,dst_rel_path,expected_algo,expected_hash,byte_size,created_at,updated_at)
 VALUES('g','backup','planned',1,'s','p','x','a',10,'','');
 UPDATE sqlite_sequence SET seq=10 WHERE name='operation_journal';")?;
        trial(&mut db)?;
        Ok(db)
    }
    #[test]
    fn protect_only_live_references() -> Result<()> {
        let db = fixture()?;
        db.execute_batch("UPDATE journal_history SET state='copied'; UPDATE journal_history SET state='verified'; DELETE FROM operation_journal")?;
        assert!(db.execute("DELETE FROM files", []).is_err());
        db.execute_batch("UPDATE journal_history SET state='failed'; DELETE FROM files; UPDATE journal_history SET state='resolved'")?;
        assert_eq!(count(&db, "SELECT file_id FROM journal_history")?, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM journal_pending")?, 0);
        assert!(db
            .execute("UPDATE journal_history SET state='planned'", [])
            .is_err());
        Ok(())
    }
    #[test]
    fn preserve_ids_and_block_unknown_states() -> Result<()> {
        let db = fixture()?;
        for state in [
            "failed",
            "committed",
            "resolved",
            "ignored",
            "rolled_back",
            "future",
        ] {
            db.execute("INSERT INTO journal_history(op_group_id,op_type,state,created_at,updated_at) VALUES('g','backup',?,'','')",[state])?;
        }
        assert_eq!(
            count(&db, "SELECT min(id) FROM journal_history WHERE id>1")?,
            11
        );
        assert_eq!(
            count(
                &db,
                "SELECT id FROM journal_review WHERE evidence='unknown_state'"
            )?,
            16
        );
        assert_eq!(count(&db, "SELECT count(*) FROM journal_pending")?, 2);
        Ok(())
    }
    #[test]
    fn destination_is_evidence_only() -> Result<()> {
        let db = fixture()?;
        for (change, expected) in [
            ("SELECT 1", "catalog_match"),
            ("UPDATE contents SET hash_hex='other'", "conflict"),
            ("UPDATE files SET presence='missing'", "not_present"),
            (
                "UPDATE journal_history SET expected_hash=NULL",
                "insufficient_identity",
            ),
            (
                "UPDATE journal_history SET dst_rel_path=NULL",
                "no_destination",
            ),
        ] {
            db.execute_batch(change)?;
            assert_eq!(
                db.query_row("SELECT evidence FROM journal_review", [], |r| r
                    .get::<_, String>(0))?,
                expected
            );
        }
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM journal_history WHERE state='planned'"
            )?,
            1
        );
        Ok(())
    }
}
fn measure(db: &Connection, label: &str, sql: &str) -> Result<Vec<i64>> {
    let mut stmt = db.prepare(sql)?;
    let mut samples = Vec::new();
    let mut ids = Vec::new();
    for i in 0..11 {
        let start = Instant::now();
        ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if i > 0 {
            samples.push(start.elapsed().as_nanos());
        }
    }
    samples.sort_unstable();
    println!("{label}_ns,{}", (samples[4] + samples[5]) / 2);
    Ok(ids)
}
fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected closed v10 snapshot")?;
    if !Path::new(&path).is_absolute() || Path::new(&format!("{path}-wal")).exists() {
        return Err("use a standalone snapshot".into());
    }
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join("b9.db");
    std::fs::copy(path, &copy)?;
    let mut db = Connection::open(copy)?;
    trial(&mut db)?;
    let sql = format!("SELECT id FROM operation_journal WHERE {PRED} ORDER BY id DESC LIMIT 100");
    let old = measure(&db, "legacy", &sql)?;
    let new = measure(
        &db,
        "pending",
        "SELECT id FROM journal_pending ORDER BY id DESC LIMIT 100",
    )?;
    db.execute_batch(&format!(
        "CREATE INDEX trial_partial ON operation_journal(id DESC) WHERE {PRED}"
    ))?;
    let partial = measure(&db, "partial", &sql)?;
    if old != new || old != partial {
        return Err("different results".into());
    }
    for (label,sql) in [
 ("history","SELECT count(*) FROM journal_history"),
 ("pending","SELECT count(*) FROM journal_pending"),
 ("failed","SELECT count(*) FROM journal_history WHERE state='failed'"),
 ("different_hash","SELECT count(*) FROM journal_history h JOIN files f ON f.id=h.file_id JOIN contents c ON c.id=f.content_id WHERE c.hash_algo=h.expected_algo AND c.hash_hex<>h.expected_hash"),
 ("old_bytes","SELECT sum(pgsize) FROM dbstat WHERE aggregate=1 AND name IN (SELECT name FROM sqlite_schema WHERE tbl_name='operation_journal' AND name<>'trial_partial')"),
 ("new_bytes","SELECT sum(pgsize) FROM dbstat WHERE aggregate=1 AND name IN (SELECT name FROM sqlite_schema WHERE tbl_name IN ('journal_history','journal_pending'))"),
 ("partial_bytes","SELECT pgsize FROM dbstat WHERE aggregate=1 AND name='trial_partial'")]{
 println!("{label},{}",count(&db,sql)?);
 }
    Ok(())
}
