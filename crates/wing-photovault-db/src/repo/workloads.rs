//! B10-5. Only temporary copies are opened for writing.
use super::*;
use std::time::Instant;
mod video {
    use crate as wing_photovault_db;
    include!("../../examples/support/video.rs");
}
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn storage_lookup<T: Copy>(
    conn: &Connection,
    labels: &HashMap<Vec<u8>, T>,
) -> rusqlite::Result<HashMap<i64, T>> {
    let mut map = HashMap::new();
    if conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? == 1003 {
        let mut stmt = conn.prepare("SELECT storage_key,id FROM storage_config")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(item) = labels.get(row.get_ref(1)?.as_bytes().unwrap()) {
                map.insert(row.get(0)?, *item);
            }
        }
    }
    Ok(map)
}
pub(super) fn projection(conn: &Connection, sql: &str) -> rusqlite::Result<String> {
    if conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? == 1003 {
        Ok(sql.replace(
            "f.storage_id",
            "(SELECT id FROM storage_config WHERE storage_key=f.storage_id)",
        ))
    } else {
        Ok(sql.to_owned())
    }
}
fn open(path: &Path, packed: bool) -> Result<Database> {
    let conn = Connection::open(path)?;
    configure_connection(&conn)?;
    register_regexp_function(&conn)?;
    if packed {
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            1003
        );
        conn.create_scalar_function(
            "stamp",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx| {
                Ok(ctx
                    .get::<Option<i64>>(0)?
                    .map(|n| chrono::DateTime::<Utc>::from_timestamp_nanos(n).to_rfc3339()))
            },
        )?;
        conn.create_scalar_function(
            "nanos",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx| {
                Ok(chrono::DateTime::parse_from_rfc3339(&ctx.get::<String>(0)?)
                    .unwrap()
                    .timestamp_nanos_opt()
                    .unwrap())
            },
        )?;
        conn.execute_batch("CREATE TEMP VIEW schema_migrations AS SELECT source_version AS version FROM main.schema_migrations;
 CREATE TEMP VIEW storages AS SELECT id,root_path,media_type,tier,priority,access_mode,backup_mode,status,failure_domain,backup_domain,stamp(last_seen_at) last_seen_at FROM prior_storages;
 CREATE TEMP TRIGGER cache_insert AFTER INSERT ON main.summary_cache WHEN typeof(new.computed_at)='text' BEGIN UPDATE summary_cache SET computed_at=nanos(new.computed_at) WHERE cache_key=new.cache_key; END;
 CREATE TEMP TRIGGER cache_update AFTER UPDATE ON main.summary_cache WHEN typeof(new.computed_at)='text' BEGIN UPDATE summary_cache SET computed_at=nanos(new.computed_at) WHERE cache_key=new.cache_key; END;
 CREATE TEMP TRIGGER pin_update AFTER UPDATE OF updated_at ON main.assets WHEN typeof(new.updated_at)='text' BEGIN UPDATE assets SET updated_at=nanos(new.updated_at) WHERE id=new.id; END;")?;
    }
    Ok(Database { conn })
}
fn elapsed(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.
}
fn sample(
    db: &mut Database,
    packed: bool,
    filters: &[FindFilter],
    round: usize,
) -> Result<serde_json::Value> {
    let mut output = Vec::new();
    let mut times = Vec::new();
    for filter in filters {
        let start = Instant::now();
        let mut f = filter.clone();
        if packed {
            if let Some(label) = &f.storage_id {
                let key: i64 = db.conn.query_row(
                    "SELECT storage_key FROM storage_config WHERE id=?",
                    [label],
                    |r| r.get(0),
                )?;
                f.storage_id = Some(key.to_string());
            }
        }
        let page = db.find_page(&f)?;
        times.push(elapsed(start));
        output.push(serde_json::to_value(page)?);
    }
    let start = Instant::now();
    let pending = if packed {
        db.conn
            .prepare("SELECT id FROM journal_pending ORDER BY id DESC LIMIT 100")?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        db.list_journal_entries(&JournalFilter {
            incomplete_only: true,
            limit: Some(100),
            ..Default::default()
        })?
        .into_iter()
        .map(|r| r.id)
        .collect()
    };
    times.push(elapsed(start));
    output.push(serde_json::json!(pending));
    db.bump_catalog_generation()?;
    let start = Instant::now();
    db.refresh_standard_summaries()?;
    times.push(elapsed(start));
    let start = Instant::now();
    let cached = (db.status()?, db.storage_coverage_matrix()?, db.stats()?);
    times.push(elapsed(start));
    let start_output = output.len();
    for key in ["status", "coverage", "stats:default"] {
        output.push(
            db.read_summary_cache::<serde_json::Value>(key)?
                .ok_or("missing summary")?,
        );
    }
    assert_eq!(
        serde_json::to_value(cached)?,
        serde_json::to_value(&output[start_output..])?
    );
    let ids = db
        .conn
        .prepare("SELECT id FROM assets ORDER BY id LIMIT 100")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let start = Instant::now();
    let n = db.set_asset_hot_pinned(&ids, round.is_multiple_of(2))?;
    times.push(elapsed(start));
    assert_eq!(n, 100);
    let kind = if packed { "integer" } else { "text" };
    for sql in ["SELECT count(*) FROM summary_cache WHERE typeof(computed_at)<>?","SELECT count(*) FROM (SELECT updated_at FROM assets ORDER BY id LIMIT 100) WHERE typeof(updated_at)<>?"]{
 assert_eq!(db.conn.query_row(sql,[kind],|r|r.get::<_,i64>(0))?,0);
 }
    let pinned: i64 = db.conn.query_row(
        "SELECT sum(hot_pinned) FROM (SELECT hot_pinned FROM assets ORDER BY id LIMIT 100)",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(pinned, if round.is_multiple_of(2) { 100 } else { 0 });
    if packed {
        db.conn.execute_batch("CREATE TEMP VIEW files AS SELECT s.id AS storage_id,f.presence,f.byte_size,f.content_id,f.role FROM main.files f CROSS JOIN storage_config s ON s.storage_key=f.storage_id")?;
        db.bump_catalog_generation()?;
        let start = Instant::now();
        db.refresh_standard_summaries()?;
        times.push(elapsed(start));
        for (i, key) in ["status", "coverage", "stats:default"].iter().enumerate() {
            assert_eq!(
                db.read_summary_cache::<serde_json::Value>(key)?.unwrap(),
                output[filters.len() + 1 + i]
            );
        }
        db.conn.execute_batch("DROP VIEW temp.files")?;
    }
    println!("ms,{round},{packed},{times:?}");
    Ok(serde_json::Value::Array(output))
}

#[test]
#[ignore = "requires closed B4 and B10-3 snapshots"]
fn compare_catalogs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut paths = Vec::new();
    for name in ["WING_V10", "WING_B10"] {
        let src = std::env::var(name)?;
        for ext in ["-wal", "-shm", "-journal"] {
            assert!(!Path::new(&format!("{src}{ext}")).try_exists()?);
        }
        let copy = dir.path().join(name);
        fs::copy(src, &copy)?;
        paths.push(copy);
    }
    video::prepare_video_trial(&paths[0])?;
    let mut old = open(&paths[0], false)?;
    let mut new = open(&paths[1], true)?;
    let label:String=old.conn.query_row("SELECT storage_id FROM files WHERE presence='present' GROUP BY storage_id ORDER BY count(*) DESC,storage_id LIMIT 1",[],|r|r.get(0))?;
    let deep:String=old.conn.query_row("SELECT captured_at FROM assets WHERE captured_at>'' ORDER BY captured_at DESC LIMIT 1 OFFSET 150000",[],|r|r.get(0))?;
    let first = FindFilter {
        limit: Some(100),
        ..Default::default()
    };
    let next = old.find_page(&first)?.next_cursor.ok_or("no next page")?;
    let (camera, lens): (String, String) = old.conn.query_row(
        "SELECT camera_model,lens_model FROM assets WHERE camera_model>'' AND lens_model>''
         GROUP BY camera_model,lens_model ORDER BY count(*) DESC,camera_model,lens_model LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let filters = [
        first.clone(),
        FindFilter {
            cursor: Some(FindCursor::decode(&next)?),
            ..first.clone()
        },
        FindFilter {
            camera: Some(camera),
            lens: Some(lens),
            ..first.clone()
        },
        FindFilter {
            cursor: Some(FindCursor {
                captured_at: deep,
                file_id: 0,
            }),
            ..first.clone()
        },
        FindFilter {
            min_iso: Some(800),
            ..first.clone()
        },
        FindFilter {
            storage_id: Some(label),
            ..first
        },
    ];
    for round in 0usize..7 {
        let (a, b) = if round.is_multiple_of(2) {
            (
                sample(&mut old, false, &filters, round)?,
                sample(&mut new, true, &filters, round)?,
            )
        } else {
            let b = sample(&mut new, true, &filters, round)?;
            (sample(&mut old, false, &filters, round)?, b)
        };
        for i in 0..filters.len() + 4 {
            assert!(a[i] == b[i], "different result at {i}");
        }
        if round == 0 {
            for i in 0..filters.len() {
                assert_eq!(a[i]["items"].as_array().unwrap().len(), 100);
                println!("rows,{i},{}", a[i]["items"].as_array().unwrap().len());
            }
        }
    }
    Ok(())
}
