//! Disposable v10 storage key benchmark. Never open a live DB as the snapshot.
use rusqlite::{params, Connection};
use std::{error::Error, path::Path, time::Instant};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

mod support;

fn measure(
    db: &mut Connection,
    mode: usize,
    round: usize,
    samples: &[(i64, String, String)],
) -> Result<Vec<i64>> {
    let key = if mode == 0 { "id" } else { "storage_key" };
    let mut results = Vec::new();
    let mut times = Vec::new();
    // TEXT can use the public name directly. Charge B5 for resolving it.
    let mut find = db.prepare(if mode == 0 {
        "SELECT id FROM files WHERE storage_id=?1 AND rel_path=?2"
    } else {
        "SELECT f.id FROM files f JOIN storages s ON s.storage_key=f.storage_id
         WHERE s.id=?1 AND f.rel_path=?2"
    })?;
    let start = Instant::now();
    for (id, storage, path) in samples {
        let found: i64 = find.query_row(params![storage, path], |r| r.get(0))?;
        assert_eq!(found, *id);
    }
    times.push(start.elapsed().as_secs_f64() * 1000.);
    drop(find);
    for sql in [
        format!("SELECT count(*) FROM files f JOIN storages s ON s.{key}=f.storage_id WHERE f.presence='present' AND s.tier='backup'"),
        "SELECT count(*) FROM (SELECT content_id FROM files WHERE presence='present' AND content_id IS NOT NULL GROUP BY content_id HAVING count(DISTINCT storage_id)>=2)".to_string(),
        "SELECT count(*) FROM (SELECT rel_path FROM files WHERE presence='present' GROUP BY rel_path HAVING min(content_id)<>max(content_id))".to_string(),
        format!("SELECT count(*) FROM files f JOIN contents c ON c.id=f.content_id JOIN storages s ON s.{key}=f.storage_id WHERE f.presence='present' AND s.tier='backup' AND c.byte_size>0"),
    ] {
        let start=Instant::now();
        results.push(db.query_row(&sql,[],|r|r.get(0))?);
        times.push(start.elapsed().as_secs_f64()*1000.);
    }
    let start = Instant::now();
    let tx = db.transaction()?;
    let changed = tx.execute(
        "UPDATE files SET last_verified_at=?1 WHERE id IN
        (SELECT id FROM files ORDER BY id LIMIT 2000 OFFSET ?2)",
        params![format!("2026-12-13T00:00:{round:02}Z"), round * 2000],
    )?;
    assert_eq!(changed, 2000);
    tx.commit()?;
    times.push(start.elapsed().as_secs_f64() * 1000.);
    println!("ms,{mode},{round},{times:?}");
    Ok(results)
}

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected snapshot path")?
        .replace('\\', "/");
    if !Path::new(&path).is_absolute()
        || path.contains(['#', '?', '%'])
        || Path::new(&format!("{path}-wal")).exists()
    {
        return Err("use a standalone snapshot with no WAL or URI escapes".into());
    }
    let uri = format!("file:{path}?mode=ro&immutable=1");
    let dir = tempfile::tempdir()?;
    let mut schema = Connection::open_in_memory()?;
    wing_photovault_db::migrations::run_migrations(&mut schema)?;
    let mut dbs = Vec::new();
    let reverse = std::env::args().nth(2).as_deref() == Some("--reverse");
    for i in 0..3 {
        let mode = if reverse { 2 - i } else { i };
        let path = dir.path().join(format!("{mode}.db"));
        let db = Connection::open(&path)?;
        db.execute("ATTACH ? AS src", [&uri])?;
        let start = Instant::now();
        support::build(
            &schema,
            &db,
            mode,
            support::Layout {
                storage: mode != 0,
                hash: mode == 2,
                ..Default::default()
            },
        )?;
        println!("verified,{mode},{:?}", start.elapsed());
        drop(db);
        dbs.push(Connection::open(path)?);
    }
    if reverse {
        dbs.reverse();
    }
    let samples = dbs[0].prepare(
        "SELECT id,storage_id,rel_path FROM files ORDER BY (id*2654435761)%4294967296 LIMIT 5000",
    )?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(samples.len(), 5000);
    let mut expected = None;
    for db in &dbs {
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL; PRAGMA wal_autocheckpoint=0",
        )?;
    }
    for round in 0..7 {
        for i in 0..3 {
            let mode = (round + i) % 3;
            let results = measure(&mut dbs[mode], mode, round, &samples)?;
            assert_eq!(expected.get_or_insert_with(|| results.clone()), &results);
            dbs[mode].execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
    }
    Ok(())
}
