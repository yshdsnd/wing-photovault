//! B6 timestamp experiment. Only use a closed standalone v10 snapshot.
mod support;
use chrono::{DateTime, Utc};
use rusqlite::{functions::FunctionFlags, params, types::Value, Connection};
use std::{error::Error, path::Path, time::Instant};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn utc(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s).ok()?.timestamp_nanos_opt()
}

fn text(n: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(n).to_rfc3339()
}

// Sortable local digits, never an instant. Preserve zero month/day sentinels.
fn civil(s: &str) -> Option<i64> {
    if s.len() != 19 {
        return None;
    }
    let mut n = 0;
    for (b, expected) in s.bytes().zip(b"####-##-##T##:##:##") {
        if *expected == b'#' {
            if !b.is_ascii_digit() {
                return None;
            }
            n = n * 10 + i64::from(b - b'0');
        } else if b != *expected {
            return None;
        }
    }
    Some(n)
}

fn local(n: i64) -> String {
    let s = format!("{n:014}");
    format!(
        "{}-{}-{}T{}:{}:{}",
        &s[..4],
        &s[4..6],
        &s[6..8],
        &s[8..10],
        &s[10..12],
        &s[12..]
    )
}

fn codecs(db: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("encode_utc", 1, flags, |ctx| {
        Ok(ctx.get::<Option<String>>(0)?.as_deref().and_then(utc))
    })?;
    db.create_scalar_function("decode_utc", 1, flags, |ctx| {
        Ok(ctx.get::<Option<i64>>(0)?.map(text))
    })?;
    db.create_scalar_function("encode_civil", 1, flags, |ctx| {
        Ok(ctx.get::<Option<String>>(0)?.as_deref().and_then(civil))
    })?;
    db.create_scalar_function("decode_civil", 1, flags, |ctx| {
        Ok(ctx.get::<Option<i64>>(0)?.map(local))
    })?;
    Ok(())
}

fn layout(mode: usize) -> support::Layout {
    support::Layout {
        storage: mode == 3,
        hash: mode == 3,
        utc: mode != 0,
        capture: mode == 2,
        memberships: false,
        keep_catalog_time: false,
    }
}

fn boundary(db: &Connection, packed: bool) -> Result<String> {
    let col = if packed {
        "decode_utc(last_verified_at)"
    } else {
        "last_verified_at"
    };
    Ok(db.query_row(
        &format!(
            "SELECT {col} FROM files WHERE last_verified_at IS NOT NULL
        ORDER BY last_verified_at LIMIT 1 OFFSET (SELECT count(last_verified_at)/2 FROM files)"
        ),
        [],
        |r| r.get(0),
    )?)
}

fn captured(db: &Connection, packed: bool) -> rusqlite::Result<Vec<i64>> {
    let col = if packed {
        "decode_civil(captured_at)"
    } else {
        "captured_at"
    };
    // Compare the complete ordering including NULLs, ties and non-calendar values.
    let mut q = db.prepare(&format!(
        "SELECT id,{col} FROM assets ORDER BY captured_at DESC,id"
    ))?;
    let mut ids = Vec::new();
    let mut last = None;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let stamp = row.get::<_, Option<String>>(1)?;
        if !ids.is_empty() {
            assert!(stamp <= last);
        }
        last = stamp;
        ids.push(row.get(0)?);
    }
    Ok(ids)
}

fn stamp(mode: usize, s: &str) -> Value {
    if mode == 0 {
        Value::Text(s.to_owned())
    } else {
        Value::Integer(utc(s).expect("validated UTC"))
    }
}

fn measure(
    db: &mut Connection,
    mode: usize,
    round: usize,
    cut: &str,
) -> Result<(i64, Vec<(i64, String)>)> {
    let mut times = Vec::new();
    let start = Instant::now();
    let count:i64=db.query_row("SELECT count(*) FROM files WHERE storage_id=(SELECT storage_id FROM files ORDER BY id LIMIT 1)
        AND last_verified_at < ?1",[stamp(mode,cut)],|r|r.get(0))?;
    times.push(start.elapsed().as_secs_f64() * 1000.);
    let start = Instant::now();
    let col = if mode == 0 {
        "last_verified_at"
    } else {
        "decode_utc(last_verified_at)"
    };
    let vals = db
        .prepare(&format!(
            "SELECT id,{col} FROM files WHERE last_verified_at IS NOT NULL ORDER BY id LIMIT 5000"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    times.push(start.elapsed().as_secs_f64() * 1000.);
    let start = Instant::now();
    let tx = db.transaction()?;
    let n=tx.execute("UPDATE files SET last_verified_at=? WHERE id IN (SELECT id FROM files ORDER BY id LIMIT 2000 OFFSET ?)",
        params![stamp(mode,&format!("2026-12-13T00:00:{round:02}.123456700+00:00")),2000*round])?;
    assert_eq!(n, 2000);
    tx.commit()?;
    times.push(start.elapsed().as_secs_f64() * 1000.);
    println!("ms,{mode},{round},{times:?}");
    Ok((count, vals))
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
    let uri = format!("file:{path}?mode=ro&immutable=1");
    let dir = tempfile::tempdir()?;
    let mut schema = Connection::open_in_memory()?;
    wing_photovault_db::migrations::run_migrations(&mut schema)?;
    let mut dbs = Vec::new();
    let mut order = None;
    let mut cut = None;
    for mode in 0..4 {
        let path = dir.path().join(format!("{mode}.db"));
        let db = Connection::open(&path)?;
        db.execute("ATTACH ? AS src", [&uri])?;
        codecs(&db)?;
        support::build(&schema, &db, mode, layout(mode))?;
        let ids = captured(&db, layout(mode).capture)?;
        if let Some(old) = &order {
            assert!(old == &ids)
        } else {
            order = Some(ids);
        }
        let date = boundary(&db, layout(mode).utc)?;
        if let Some(old) = &cut {
            assert!(old == &date)
        } else {
            cut = Some(date);
        }
        println!("verified,{mode}");
        drop(db);
        let db = Connection::open(path)?;
        codecs(&db)?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL; PRAGMA wal_autocheckpoint=0",
        )?;
        dbs.push(db);
    }
    let cut = cut.ok_or("missing boundary")?;
    for round in 0..9 {
        let mut expected = None;
        for i in 0..4 {
            let m = (round + i) % 4;
            let result = measure(&mut dbs[m], m, round, &cut)?;
            if let Some(old) = &expected {
                assert!(old == &result)
            } else {
                expected = Some(result);
            }
            dbs[m].execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
    }
    Ok(())
}

#[test]
fn timestamp_round_trip() {
    for s in [
        "1969-12-31T23:59:59.999999999+00:00",
        "2026-12-13T00:00:00.123456700+00:00",
        "2026-12-13T00:00:00.123+00:00",
    ] {
        assert_eq!(text(utc(s).unwrap()), s);
    }
    for s in ["0000-00-00T00:00:00", "2026-12-13T01:23:45"] {
        assert_eq!(local(civil(s).unwrap()), s);
        assert!(utc(s).is_none());
    }
    assert!(utc("2500-01-01T00:00:00+00:00").is_none());
    assert!(civil("2026-12-13T00:00:00Z").is_none());
}
