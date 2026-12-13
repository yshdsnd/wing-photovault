//! Compare hash representations on a closed, standalone v10 snapshot.
//! Only scratch databases are writable. No paths or hash values are reported.
use rusqlite::{params, Connection};
use std::{error::Error, time::Instant};
type Result<T> = std::result::Result<T, Box<dyn Error>>;
const TABLES: [&str; 4] = [
    "contents",
    "operation_journal",
    "quarantine_records",
    "trash_records",
];
const HASHES: [&str; 4] = ["hash_hex", "partial_hash", "expected_hash", "actual_hash"];

fn inventory(db: &Connection) -> Result<()> {
    let mut q = db.prepare(
        "SELECT s.type,s.tbl_name,d.name,d.pgsize,d.unused FROM dbstat('src') d
        LEFT JOIN src.sqlite_schema s ON s.name=d.name WHERE d.aggregate=1 ORDER BY d.pgsize DESC",
    )?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "size,{},{},{},{},{}",
            r.get::<_, Option<String>>(0)?.unwrap_or("table".into()),
            r.get::<_, Option<String>>(1)?
                .unwrap_or("sqlite_schema".into()),
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?
        );
    }
    for p in ["page_count", "page_size", "freelist_count"] {
        println!(
            "{p},{}",
            db.query_row(&format!("PRAGMA src.{p}"), [], |r| r.get::<_, i64>(0))?
        );
    }
    Ok(())
}

fn build(db: &Connection, schema: &Connection, mode: usize) -> Result<()> {
    db.execute_batch(
        "PRAGMA foreign_keys=OFF; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; BEGIN",
    )?;
    for table in TABLES {
        // Only use DDL from the application's own migrations.
        let mut ddl: String =
            schema.query_row("SELECT sql FROM sqlite_schema WHERE name=?", [table], |r| {
                r.get(0)
            })?;
        let cols = schema
            .prepare("SELECT name FROM pragma_table_info(?) ORDER BY cid")?
            .query_map([table], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut select = Vec::new();
        let mut check = Vec::new();
        for c in cols {
            if HASHES.contains(&c.as_str())
                && (mode == 2 || (mode == 1 && c == "hash_hex" && table == "contents"))
            {
                let start = ddl.find(&c).ok_or("missing hash column")?;
                let i = start + ddl[start..].find("TEXT").ok_or("unexpected type")?;
                ddl.replace_range(i..i + 4, "BLOB");
                let invalid:bool=db.query_row(&format!("SELECT EXISTS(SELECT 1 FROM src.{table} WHERE {c} IS NOT NULL AND (length({c})!=64 OR unhex({c}) IS NULL OR lower(hex(unhex({c}))) IS NOT {c}))"),[],|r|r.get(0))?;
                if invalid {
                    return Err("not canonical 32-byte hex".into());
                }
                select.push(format!("unhex({c})"));
                check.push(format!(
                    "CASE WHEN a.{c} IS NOT NULL THEN lower(hex(a.{c})) END IS b.{c}"
                ));
            } else {
                select.push(c.clone());
                check.push(format!("a.{c} IS b.{c}"));
            }
        }
        db.execute_batch(&ddl)?;
        db.execute_batch(&format!(
            "INSERT INTO main.{table} SELECT {} FROM src.{table} ORDER BY id",
            select.join(",")
        ))?;
        for sql in schema.prepare("SELECT sql FROM sqlite_schema WHERE tbl_name=? AND type='index' AND sql IS NOT NULL")?.query_map([table],|r|r.get::<_,String>(0))? {
            db.execute_batch(&sql?)?;
        }
        let equal:bool=db.query_row(&format!("SELECT (SELECT count(*) FROM main.{table})=(SELECT count(*) FROM src.{table}) AND NOT EXISTS(SELECT 1 FROM src.{table} b LEFT JOIN main.{table} a USING(id) WHERE NOT ({}))",check.join(" AND ")),[],|r|r.get(0))?;
        if !equal {
            return Err("round trip mismatch".into());
        }
    }
    db.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE)")?;
    let mut q = db.prepare("SELECT name,pgsize FROM dbstat('main') WHERE aggregate=1")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "built,{mode},{},{}",
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?
        );
    }
    Ok(())
}

struct Sample {
    fresh: String,
    id: i64,
    hash: String,
    partial: String,
    size: i64,
}

fn run(db: &mut Connection, mode: usize, round: usize, keys: &[Sample]) -> Result<()> {
    let decode = if mode == 0 { "?1" } else { "unhex(?1)" };
    let partial = if mode == 2 { "unhex(?2)" } else { "?2" };
    let output = if mode == 0 {
        "hash_hex"
    } else {
        "lower(hex(hash_hex))"
    };
    let mut timings = Vec::new();
    let insert = format!("INSERT INTO contents(hash_algo,hash_hex,partial_hash,byte_size,media_kind,format,created_at)
        VALUES('blake3',{decode},{partial},?3,'image','jpg','2026-12-13T00:00:00Z')
        ON CONFLICT(hash_algo,hash_hex) DO NOTHING");
    let partial_query = format!("SELECT EXISTS(SELECT 1 FROM contents c CROSS JOIN src.files f ON f.content_id=c.id
        WHERE c.byte_size=?1 AND (c.partial_hash={partial} OR c.partial_hash IS NULL) AND f.presence='present')");
    for (kind, sql) in [
        ("hit",format!("SELECT id FROM contents WHERE hash_algo='blake3' AND hash_hex={decode}")),
        ("partial",partial_query.clone()),
        ("export",format!("SELECT {output} FROM contents WHERE id=?1")),
        ("duplicate",insert.clone()),
        ("miss",format!("SELECT EXISTS(SELECT 1 FROM contents WHERE hash_algo='blake3' AND hash_hex={decode})")),
        ("new",insert),
    ] {
        let tx=db.transaction()?;
        let mut q=tx.prepare(&sql)?;
        let mut hits=0;
        let start=Instant::now();
        for k in keys {
            match kind {
                "hit"=>assert_eq!(q.query_row([&k.hash],|r|r.get::<_,i64>(0))?,k.id),
                "partial"=>hits+=q.query_row(params![k.size,k.partial],|r|r.get::<_,i64>(0))?,
                "export"=>assert!(q.query_row([k.id],|r|r.get::<_,String>(0))?==k.hash),
                "duplicate"=>assert_eq!(q.execute(params![k.hash,k.partial,k.size])?,0),
                "miss"=>assert!(!q.query_row([&k.fresh],|r|r.get::<_,bool>(0))?),
                _=>assert_eq!(q.execute(params![k.fresh,k.partial,k.size])?,1),
            }
        }
        drop(q);
        tx.commit()?;
        timings.push(start.elapsed().as_secs_f64()*1000.);
        if kind=="partial" {println!("partial_hits,{mode},{round},{hits}");}
    }
    if round == 0 {
        for sql in [partial_query.replace("CROSS JOIN", "JOIN"), partial_query] {
            let mut q = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            for detail in q.query_map(params![keys[0].size, keys[0].partial], |r| {
                r.get::<_, String>(3)
            })? {
                println!("plan,{mode},{}", detail?);
            }
            let mut stmt = db.prepare(&sql)?;
            let start = Instant::now();
            let mut hits = 0;
            for k in &keys[..20] {
                hits += stmt.query_row(params![k.size, k.partial], |r| r.get::<_, i64>(0))?;
            }
            println!(
                "sample20,{mode},{hits},{}",
                start.elapsed().as_secs_f64() * 1000.
            );
        }
    }
    println!("ms,{mode},{round},{timings:?}");
    Ok(())
}

// Isolate the query-plan effect on the original schema, without rebuilding tables.
fn probe(uri: &str) -> Result<()> {
    use rusqlite::OpenFlags;
    let db = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    let keys = db
        .prepare(
            "SELECT byte_size,partial_hash FROM contents WHERE hash_algo='blake3'
         AND partial_hash IS NOT NULL ORDER BY (id*2654435761)%4294967296 LIMIT 20",
        )?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(keys.len(), 20);
    let sql = "SELECT EXISTS(SELECT 1 FROM contents c JOIN files f ON f.content_id=c.id
        WHERE c.byte_size=?1 AND (c.partial_hash=?2 OR c.partial_hash IS NULL) AND f.presence='present')";
    let mut expected = None;
    for query in [
        sql.replace("JOIN", "CROSS JOIN"),
        sql.to_owned(),
        sql.replace("JOIN", "CROSS JOIN"),
    ] {
        let mut q = db.prepare(&query)?;
        let start = Instant::now();
        let mut results = Vec::new();
        for (size, hash) in &keys {
            results.push(q.query_row(params![size, hash], |r| r.get::<_, bool>(0))?);
        }
        let elapsed = start.elapsed();
        println!(
            "original,cross={},hits={},ms={:.3}",
            query.contains("CROSS"),
            results.iter().filter(|x| **x).count(),
            elapsed.as_secs_f64() * 1000.
        );
        if let Some(first) = &expected {
            assert_eq!(first, &results);
        } else {
            expected = Some(results);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("provide an absolute snapshot path")?
        .replace('\\', "/");
    if path.contains(['?', '#', '%'])
        || !std::path::Path::new(&path).is_absolute()
        || std::path::Path::new(&format!("{path}-wal")).exists()
    {
        return Err("expected standalone absolute path without URI escapes or WAL".into());
    }
    let uri = format!("file:{path}?mode=ro&immutable=1");
    if std::env::args().nth(2).as_deref() == Some("--probe") {
        return probe(&uri);
    }
    let mut schema = Connection::open_in_memory()?;
    wing_photovault_db::migrations::run_migrations(&mut schema)?;
    let dir = tempfile::tempdir()?;
    let option = std::env::args().nth(2);
    let reverse = option.as_deref() == Some("--reverse");
    let memory = option.as_deref() == Some("--memory");
    let mut dbs = Vec::new();
    for i in 0..3 {
        let mode = if reverse { 2 - i } else { i };
        let db = if memory {
            Connection::open_in_memory()?
        } else {
            Connection::open(dir.path().join(format!("{mode}.db")))?
        };
        db.execute("ATTACH ? AS src", [&uri])?;
        if mode == 0 {
            println!("sqlite,{}", rusqlite::version());
            inventory(&db)?;
        }
        build(&db, &schema, mode)?;
        dbs.push(db);
    }
    if reverse {
        dbs.reverse();
    }
    let keys = dbs[0]
        .prepare(
            "SELECT id,hash_hex,partial_hash,byte_size FROM contents
         WHERE hash_algo='blake3' AND partial_hash IS NOT NULL
         ORDER BY (id*2654435761)%4294967296 LIMIT 35000",
        )?
        .query_map([], |r| {
            let hash: String = r.get(1)?;
            let fresh = format!("{}00000000", &hash[..56]);
            Ok(Sample {
                id: r.get(0)?,
                hash,
                partial: r.get(2)?,
                size: r.get(3)?,
                fresh,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(keys.len(), 35000);
    for round in 0..7 {
        let keys = &keys[round * 5000..(round + 1) * 5000];
        for i in 0..3 {
            let mode = (round + i) % 3;
            run(&mut dbs[mode], mode, round, keys)?;
        }
    }
    Ok(())
}
