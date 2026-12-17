//! B1: compare the v10 file projection with independent membership on scratch DBs.
mod support;
use rusqlite::{params, Connection};
use std::{error::Error, path::Path, time::Instant};
use wing_photovault_db::repo::Database;
#[path = "support/video.rs"]
mod video;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn preflight(db: &Connection) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT content_id,group_concat(DISTINCT asset_id) FROM (
        SELECT content_id,asset_id FROM files
        UNION ALL SELECT content_id,asset_id FROM quarantine_records WHERE status='quarantined'
        UNION ALL SELECT content_id,asset_id FROM trash_records WHERE status='trashed'
    ) WHERE content_id IS NOT NULL AND asset_id IS NOT NULL
    GROUP BY content_id HAVING count(DISTINCT asset_id)>1",
    )?;
    let mut rows = stmt.query([])?;
    let mut conflicts = 0;
    while let Some(row) = rows.next()? {
        conflicts += 1;
        eprintln!(
            "conflict content_id={} asset_ids={}",
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?
        );
    }
    if conflicts != 0 {
        return Err(format!("{conflicts} conflicting contents; resolve before building B1").into());
    }
    Ok(())
}

fn audit(db: &Connection) -> Result<()> {
    // Independent set comparison, in both directions. Do not infer owners by hash alone.
    db.execute_batch(
        "CREATE TEMP TABLE evidence(
        asset_id INTEGER NOT NULL, content_id INTEGER NOT NULL,
        PRIMARY KEY(asset_id,content_id)) WITHOUT ROWID",
    )?;
    for (table, condition) in [
        ("files", "1"),
        ("quarantine_records", "status='quarantined'"),
        ("trash_records", "status='trashed'"),
    ] {
        let n = db.execute(
            &format!(
                "INSERT OR IGNORE INTO evidence SELECT asset_id,content_id
            FROM {table} WHERE {condition} AND asset_id IS NOT NULL AND content_id IS NOT NULL"
            ),
            [],
        )?;
        println!("added,{table},{n}");
    }
    for (a, b) in [
        ("asset_contents", "evidence"),
        ("evidence", "asset_contents"),
    ] {
        if db
            .prepare(&format!(
                "SELECT * FROM {a} EXCEPT SELECT * FROM {b} LIMIT 1"
            ))?
            .exists([])?
        {
            return Err("membership mismatch".into());
        }
    }
    for (name,sql) in [
        ("multi","SELECT count(*) FROM (SELECT content_id FROM asset_contents GROUP BY content_id HAVING count(*)>1)"),
        ("unassigned","SELECT count(*) FROM files WHERE asset_id IS NULL AND content_id IS NOT NULL"),
        ("orphan_assets","SELECT count(*) FROM assets a WHERE NOT EXISTS(SELECT 1 FROM asset_contents ac WHERE ac.asset_id=a.id)"),
        ("orphan_contents","SELECT count(*) FROM contents c WHERE NOT EXISTS(SELECT 1 FROM asset_contents ac WHERE ac.content_id=c.id)"),
        ("ambiguous_files","SELECT count(*) FROM files WHERE content_id IN (SELECT content_id FROM asset_contents GROUP BY content_id HAVING count(*)>1)"),
        ("history_only","SELECT count(*) FROM (SELECT asset_id,content_id FROM quarantine_records WHERE status='trashed' EXCEPT SELECT * FROM asset_contents)"),
    ] {
        println!("{name},{}",db.query_row(sql,[],|r|r.get::<_,i64>(0))?);
    }
    db.execute_batch("DROP TABLE temp.evidence")?;
    Ok(())
}

fn measure(
    db: &mut Connection,
    links: bool,
    samples: &[(i64, i64, i64)],
    round: usize,
) -> Result<Vec<Vec<i64>>> {
    let mut answers = Vec::with_capacity(samples.len() * 2);
    let mut times = Vec::new();
    let table = if links { "asset_contents" } else { "files" };
    for (key, val) in [("asset_id", "content_id"), ("content_id", "asset_id")] {
        let mut stmt = db.prepare(&format!(
            "SELECT DISTINCT {val} FROM {table} WHERE {key}=? AND {val} IS NOT NULL"
        ))?;
        let start = Instant::now();
        for &(_, a, c) in samples {
            let (id, expected) = if key == "asset_id" { (a, c) } else { (c, a) };
            let mut rows = stmt.query([id])?;
            let mut ids = Vec::new();
            while let Some(row) = rows.next()? {
                ids.push(row.get::<_, i64>(0)?);
            }
            ids.sort_unstable();
            assert!(ids.contains(&expected));
            answers.push(ids);
        }
        times.push(start.elapsed().as_secs_f64() * 1000.);
    }
    let start = Instant::now();
    let sql = if links {
        "SELECT count(*) FROM asset_contents"
    } else {
        "SELECT count(*) FROM (
            SELECT asset_id,content_id FROM files WHERE asset_id IS NOT NULL AND content_id IS NOT NULL
            UNION SELECT asset_id,content_id FROM quarantine_records WHERE status='quarantined' AND asset_id IS NOT NULL AND content_id IS NOT NULL
            UNION SELECT asset_id,content_id FROM trash_records WHERE status='trashed' AND asset_id IS NOT NULL AND content_id IS NOT NULL)"
    };
    let count: i64 = db.query_row(sql, [], |r| r.get(0))?;
    times.push(start.elapsed().as_secs_f64() * 1000.);
    answers.push(vec![count]);
    // Reassign whole contents to one fresh asset, then undo this batch.
    let tx = db.transaction()?;
    let dest: i64 = tx.query_row(
        "INSERT INTO assets(created_at,updated_at) VALUES('test','test') RETURNING id",
        [],
        |r| r.get(0),
    )?;
    let mut update = tx.prepare(if links {
        "UPDATE asset_contents SET asset_id=? WHERE content_id=? AND asset_id=?"
    } else {
        "UPDATE files SET asset_id=? WHERE content_id=? AND asset_id=?"
    })?;
    let mut seen = std::collections::HashSet::new();
    let start = Instant::now();
    for &(_, aid, cid) in samples {
        if seen.insert(cid) {
            assert!(update.execute(params![dest, cid, aid])? > 0);
            if seen.len() == 1000 {
                break;
            }
        }
    }
    assert_eq!(seen.len(), 1000);
    times.push(start.elapsed().as_secs_f64() * 1000.);
    drop(update);
    let mut moved = tx.prepare("SELECT id FROM files WHERE asset_id=? ORDER BY id")?;
    answers.push(
        moved
            .query_map([dest], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    drop(moved);
    tx.rollback()?;
    println!("ms,{},{round},{count},{times:?}", usize::from(links));
    Ok(answers)
}

#[test]
fn memberships_survive_last_copy_and_respect_recovery_state() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE assets(id INTEGER PRIMARY KEY);
         CREATE TABLE contents(id INTEGER PRIMARY KEY);
         CREATE TABLE files(asset_id,content_id,
            FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id) ON UPDATE CASCADE);
         CREATE TABLE quarantine_records(asset_id,content_id,status);
         CREATE TABLE trash_records(asset_id,content_id,status);
         INSERT INTO assets VALUES(1),(2);
         INSERT INTO contents VALUES(10),(20),(30),(40),(50);
         PRAGMA foreign_keys=OFF;
         INSERT INTO files VALUES(1,10),(1,10),(2,10),(NULL,20),(2,NULL),(NULL,10);
         INSERT INTO quarantine_records VALUES(1,30,'quarantined'),(1,40,'trashed');
         INSERT INTO trash_records VALUES(2,50,'trashed'),(1,40,'deleted'),(2,20,'restored');",
    )?;
    assert!(preflight(&db).is_err());
    db.execute(
        "UPDATE files SET asset_id=1 WHERE content_id=10 AND asset_id=2",
        [],
    )?;
    db.execute("INSERT INTO trash_records VALUES(2,10,'trashed')", [])?;
    assert!(preflight(&db).is_err());
    db.execute("DELETE FROM trash_records WHERE content_id=10", [])?;
    preflight(&db)?;
    db.execute_batch(include_str!("support/memberships.sql"))?;
    db.execute_batch("PRAGMA foreign_keys=ON")?;
    audit(&db)?;
    assert!(db
        .execute("INSERT INTO asset_contents VALUES(2,10)", [])
        .is_err());
    assert!(db
        .execute("UPDATE files SET asset_id=2 WHERE rowid=1", [])
        .is_err());
    db.execute(
        "UPDATE asset_contents SET asset_id=2 WHERE content_id=10",
        [],
    )?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM files WHERE content_id=10 AND asset_id=2",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        3
    );
    db.execute(
        "UPDATE asset_contents SET asset_id=1 WHERE content_id=10",
        [],
    )?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM files WHERE content_id=10 AND asset_id IS NULL",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    db.execute("DELETE FROM files WHERE content_id=10", [])?;
    let rows = db
        .prepare("SELECT * FROM asset_contents ORDER BY asset_id,content_id")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(rows, [(1, 10), (1, 30), (2, 50)]);
    db.execute("INSERT INTO files VALUES(1,10)", [])?;
    let err = db
        .execute("INSERT INTO files VALUES(2,30)", [])
        .unwrap_err();
    assert_eq!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

// Compare v10's unlink with the corresponding B1 ownership change after timing.
fn verify_unlink(path: &Path, b1: &Connection, file_id: i64) -> Result<()> {
    let mut catalog = Database::open(path)?;
    let plan = catalog.plan_unlink_derivative(file_id, true)?;
    let cid = plan.content_id.ok_or("expected a known Content")?;
    if plan.affected_files.len() < 2 {
        return Err("select a linked video with multiple copies".into());
    }
    assert!(catalog.unlink_derivative_file(file_id).is_err());
    let result = catalog.unlink_derivative_file_with_scope(file_id, true)?;
    assert_eq!(plan.affected_files, result.affected_files);
    drop(catalog);
    let v10 = Connection::open(path)?;
    preflight(&v10)?;
    assert!(!v10.prepare("PRAGMA foreign_key_check")?.exists([])?);
    drop(v10);
    b1.execute(
        "ATTACH ? AS after_unlink",
        [path.to_str().ok_or("invalid path")?],
    )?;
    let tx = b1.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO main.assets SELECT * FROM after_unlink.assets WHERE id=?",
        [result.new_asset_id],
    )?;
    assert_eq!(
        tx.execute(
            "UPDATE main.asset_contents SET asset_id=? WHERE content_id=? AND asset_id=?",
            params![result.new_asset_id, cid, plan.old_asset_id]
        )?,
        1
    );
    let different: i64 = tx.query_row(
        "SELECT count(*) FROM main.files f LEFT JOIN after_unlink.files v ON v.id=f.id
        WHERE f.asset_id IS NOT v.asset_id OR f.content_id IS NOT v.content_id OR v.id IS NULL",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(different, 0);
    assert_eq!(
        tx.query_row(
            "SELECT count(*) FROM after_unlink.files WHERE asset_id=? AND content_id=?",
            params![result.new_asset_id, cid],
            |r| r.get::<_, usize>(0)
        )?,
        plan.affected_files.len()
    );
    assert!(!tx.prepare("PRAGMA main.foreign_key_check")?.exists([])?);
    tx.rollback()?;
    println!(
        "unlink,copies={},ownership_differences={different}",
        plan.affected_files.len()
    );
    Ok(())
}

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected snapshot")?
        .replace('\\', "/");
    if !Path::new(&path).is_absolute()
        || path.contains(['#', '?', '%'])
        || Path::new(&format!("{path}-wal")).exists()
    {
        return Err("use a closed standalone snapshot".into());
    }
    let dir = tempfile::tempdir()?;
    let mut args = std::env::args().skip(2);
    let trial = match args.next().as_deref() {
        None => None,
        Some("--verify-v2v") => Some(
            args.next()
                .ok_or("expected multi-copy file ID")?
                .parse::<i64>()?,
        ),
        _ => return Err("expected --verify-v2v <file_id>".into()),
    };
    let path = if trial.is_some() {
        let copy = dir.path().join("linked.db");
        std::fs::copy(&path, &copy)?;
        video::prepare_video_trial(&copy)?;
        copy.to_str().ok_or("invalid path")?.replace('\\', "/")
    } else {
        path
    };
    let uri = format!("file:{path}?mode=ro&immutable=1");
    preflight(&Connection::open_with_flags(
        &uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )?)?;
    let mut schema = Connection::open_in_memory()?;
    wing_photovault_db::migrations::run_migrations(&mut schema)?;
    let mut dbs = Vec::new();
    for mode in 0..2 {
        let temp = dir.path().join(format!("{mode}.db"));
        let db = Connection::open(&temp)?;
        db.execute("ATTACH ? AS src", [&uri])?;
        support::build(
            &schema,
            &db,
            mode,
            support::Layout {
                memberships: mode == 1,
                ..Default::default()
            },
        )?;
        if mode == 1 {
            audit(&db)?;
        }
        drop(db);
        let db = Connection::open(temp)?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL")?;
        dbs.push(db);
    }
    // Restrict the file-only lookup comparison to keys with identical semantics.
    let samples = dbs[1]
        .prepare(
            "WITH extra AS MATERIALIZED (
             SELECT asset_id,content_id FROM asset_contents
             EXCEPT SELECT asset_id,content_id FROM files
         )
         SELECT id,asset_id,content_id FROM files
         WHERE asset_id IS NOT NULL AND content_id IS NOT NULL
           AND asset_id NOT IN (SELECT asset_id FROM extra)
           AND content_id NOT IN (SELECT content_id FROM extra)
         ORDER BY (id*2654435761)%4294967296 LIMIT 5000",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(samples.len(), 5000);
    for round in 0..7 {
        let mut expected = None;
        for i in 0..2 {
            let mode = (i + round) % 2;
            let result = measure(&mut dbs[mode], mode == 1, &samples, round)?;
            if let Some(first) = &expected {
                assert!(first == &result);
            } else {
                expected = Some(result);
            }
        }
    }
    if let Some(file_id) = trial {
        verify_unlink(&dir.path().join("0.db"), &dbs[1], file_id)?;
    }
    Ok(())
}
