//! B2: compare content-backed EXIF projections on a disposable v10 snapshot.
#[path = "support/representatives.rs"]
mod representatives;
#[path = "support/video.rs"]
mod video;
use representatives::{choose, recover_all, refine, setup};
#[cfg(test)]
use representatives::{offset, recover, valid_capture};
use rusqlite::{params, Connection};
#[cfg(test)]
use serde_json::Value;
use std::{error::Error, path::Path, time::Instant};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

const CACHE: &str = "INSERT INTO projected
    SELECT id,content_id,captured_at,captured_subsec,captured_offset_minutes,camera_model,lens_model
    FROM resolved";

fn review_differences(db: &Connection) -> Result<()> {
    let mut stmt=db.prepare("SELECT c.format, count(*),
        sum(a.captured_at IS NOT r.captured_at), sum(a.lens_model IS NOT NULL AND r.lens_model IS NULL),
        sum(a.width IS NOT r.width OR a.height IS NOT r.height)
        FROM resolved r JOIN assets a ON a.id=r.id JOIN contents c ON c.id=r.content_id
        WHERE a.captured_at IS NOT r.captured_at OR a.lens_model IS NOT r.lens_model
        OR a.width IS NOT r.width OR a.height IS NOT r.height GROUP BY c.format")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        println!(
            "review,{},{},{},{},{}",
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?
        );
    }
    Ok(())
}

fn report(db: &Connection) -> Result<()> {
    for (key,sql) in [
        ("metadata","SELECT count(*) FROM content_metadata"),
        ("assets","SELECT count(*) FROM assets"),
        ("chosen","SELECT count(*) FROM chosen"),
        ("raw","SELECT count(*) FROM chosen p JOIN contents c ON c.id=p.content_id WHERE media_kind='raw'"),
        ("known_offset","SELECT count(captured_offset_minutes) FROM resolved"),
        ("assets_with_offset","SELECT count(DISTINCT asset_id) FROM asset_contents JOIN capture_offsets USING(content_id)"),
        ("conflicting_offsets","SELECT count(*) FROM (SELECT asset_id FROM asset_contents JOIN capture_offsets USING(content_id) GROUP BY asset_id HAVING count(DISTINCT captured_offset_minutes)>1)"),
        ("multiple_dates","SELECT count(*) FROM (SELECT asset_id FROM asset_contents JOIN content_metadata USING(content_id) GROUP BY asset_id HAVING count(DISTINCT captured_at)>1)"),
        ("off_source_tuple","SELECT count(*) FROM assets a WHERE a.captured_at IS NOT NULL AND NOT EXISTS(
                SELECT 1 FROM asset_contents ac JOIN content_metadata m USING(content_id) WHERE ac.asset_id=a.id AND m.captured_at=a.captured_at AND m.captured_subsec IS a.captured_subsec)"),
        ("missing_source","SELECT count(*) FROM assets a JOIN resolved r USING(id) WHERE r.content_id IS NULL AND a.captured_at IS NOT NULL"),
        ("unusable_time","SELECT count(*) FROM resolved WHERE captured_at IS NOT NULL AND NOT valid_capture(captured_at)"),
        ("time_regression","SELECT count(*) FROM assets a JOIN resolved r USING(id) WHERE valid_capture(a.captured_at) AND NOT valid_capture(r.captured_at)"),
        ("cache_diff","SELECT count(*) FROM (SELECT id,content_id,captured_at,captured_subsec,captured_offset_minutes,camera_model,lens_model FROM resolved EXCEPT SELECT * FROM projected)")
    ] {
        let n=db.query_row(sql,[],|r|r.get::<_,i64>(0))?;
        println!("{key},{n}");
        if key=="cache_diff"{assert_eq!(n,0);}
    }
    for col in [
        "captured_at",
        "captured_subsec",
        "camera_model",
        "lens_model",
        "camera_serial",
        "width",
        "height",
        "duration_ms",
        "fps",
    ] {
        let sql=format!("SELECT count(*),count(*) FILTER(WHERE a.{col} IS NOT NULL AND r.{col} IS NULL),count(*) FILTER(WHERE a.{col} IS NULL AND r.{col} IS NOT NULL) FROM assets a JOIN resolved r USING(id) WHERE a.{col} IS NOT r.{col}");
        let result = db.query_row(&sql, [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        println!("diff,{col},{result:?}");
    }
    let mut sizes=db.prepare("SELECT name,pgsize FROM dbstat WHERE aggregate=1 AND name IN ('capture_offsets','chosen','projected','projected_time','projected_gear')")?;
    let mut rows = sizes.query([])?;
    while let Some(r) = rows.next()? {
        println!("bytes,{},{}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?);
    }
    Ok(())
}

fn measure(db: &Connection) -> Result<()> {
    let gear:(String,String)=db.query_row("SELECT camera_model,lens_model FROM projected WHERE camera_model IS NOT NULL AND lens_model IS NOT NULL GROUP BY camera_model,lens_model ORDER BY count(*) DESC,camera_model,lens_model LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    for round in 0..7 {
        let mut previous = None;
        for i in 0..2 {
            let src = ["resolved", "projected"][(i + round) % 2];
            let mut times = Vec::new();
            let mut ids = Vec::new();
            for cond in ["", "WHERE camera_model=?1 AND lens_model=?2"] {
                let mut q = db.prepare(&format!(
                    "SELECT id FROM {src} {cond} ORDER BY captured_at DESC,id LIMIT 100"
                ))?;
                let start = Instant::now();
                let mut rows = if cond.is_empty() {
                    q.query([])?
                } else {
                    q.query(params![gear.0, gear.1])?
                };
                let mut list = Vec::new();
                while let Some(r) = rows.next()? {
                    list.push(r.get::<_, i64>(0)?);
                }
                times.push(start.elapsed().as_secs_f64() * 1000.);
                ids.push(list);
            }
            if let Some(other) = &previous {
                assert_eq!(other, &ids);
            } else {
                previous = Some(ids);
            }
            println!("ms,{round},{src},{times:?}");
        }
    }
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
    let copy = dir.path().join("b2.db");
    std::fs::copy(path, &copy)?;
    if std::env::args().nth(2).as_deref() == Some("--verify-v2v") {
        video::prepare_video_trial(&copy)?;
    }
    let mut db = Connection::open(copy)?;
    db.execute_batch("PRAGMA foreign_keys=ON;PRAGMA synchronous=NORMAL;")?;
    let tx = db.transaction()?;
    tx.execute_batch(include_str!("support/memberships.sql"))?;
    setup(&tx)?;
    recover_all(&tx)?;
    let start = Instant::now();
    choose(&tx)?;
    println!("select_ms,{}", start.elapsed().as_millis());
    println!("raw_priority");
    tx.execute_batch(CACHE)?;
    report(&tx)?;
    tx.execute("DELETE FROM projected", [])?;
    let start = Instant::now();
    refine(&tx)?;
    println!("refine_ms,{}", start.elapsed().as_millis());
    let start = Instant::now();
    tx.execute_batch(CACHE)?;
    println!("cache_ms,{}", start.elapsed().as_millis());
    tx.commit()?;
    println!("preferred");
    report(&db)?;
    review_differences(&db)?;
    measure(&db)?;
    assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn offsets_require_matching_local_time_and_precision() {
        for (value, expected) in [
            ("+00:00", 0),
            ("+09:00", 540),
            ("-03:30", -210),
            ("+05:45", 345),
        ] {
            assert_eq!(offset(value), Some(expected));
        }
        for value in ["", "Z", "+14:30", "+09:60", "09:00", "-1:00"] {
            assert_eq!(offset(value), None);
        }
        let date = Some("2026-12-13T00:01:00");
        let mut tags = json!({"DateTimeOriginal":"2026:12:13 00:01:00","SubSecTimeOriginal":"07","OffsetTimeOriginal":"+09:00"});
        assert_eq!(recover(&tags, date, Some("07")), Some(540));
        assert_eq!(
            recover(&tags, Some("2026-12-12T15:01:00"), Some("07")),
            None
        );
        tags["SubSecTimeOriginal"] = json!(7);
        assert_eq!(recover(&tags, date, Some("07")), None);
        assert_eq!(recover(&tags, date, Some("7")), Some(540));
        tags["OffsetTimeOriginal"] = Value::Null;
        assert_eq!(recover(&tags, date, Some("7")), None);
        assert!(!valid_capture("0000-00-00T00:00:00"));
    }

    #[test]
    fn representative_keeps_a_single_source_and_ignores_copy_count() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        wing_photovault_db::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO assets(id,created_at,updated_at) VALUES (1,'',''),(2,'',''),(3,'','');
            INSERT INTO storages(id,root_path,media_type,tier,created_at,updated_at) VALUES('s','/','hdd','hot','','');
            INSERT INTO contents(id,hash_algo,hash_hex,byte_size,media_kind,format,created_at) VALUES
            (1,'x','1',10,'raw','cr3',''),(2,'x','2',10,'image','jpeg',''),
            (3,'x','3',10,'video','mov',''),(4,'x','4',10,'video','mp4',''),
            (5,'x','5',10,'other','thm','');
            INSERT INTO files(storage_id,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,asset_id,content_id,role,created_at,updated_at)
            SELECT 's',hash_hex,'n','n',format,10,0,(id+1)/2,id,CASE id WHEN 4 THEN 'exported' WHEN 5 THEN 'sidecar' ELSE 'original' END,'','' FROM contents;
            INSERT INTO files(storage_id,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,asset_id,content_id,role,created_at,updated_at)
            VALUES('s','6','n','n','mp4',10,0,2,4,'backup','','');
            INSERT INTO content_metadata(content_id,extractor,captured_at,captured_subsec,extracted_at)
            SELECT id,'test','2026-12-13T00:01:00',CASE WHEN id IN (2,4) THEN '07' END,'' FROM contents;")?;
        db.execute_batch(include_str!("support/memberships.sql"))?;
        setup(&db)?;
        db.execute_batch("INSERT INTO capture_offsets VALUES(2,540),(4,-240),(5,0)")?;
        choose(&db)?;
        assert_eq!(
            db.query_row("SELECT content_id FROM chosen WHERE asset_id=1", [], |r| {
                r.get::<_, i64>(0)
            })?,
            1
        );
        refine(&db)?;
        db.execute_batch(CACHE)?;
        let rows=db.prepare("SELECT content_id,captured_subsec,captured_offset_minutes FROM projected ORDER BY id")?
            .query_map([],|r|Ok((r.get::<_,Option<i64>>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<i64>>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            rows,
            [
                (Some(2), Some("07".into()), Some(540)),
                (Some(3), None, None),
                (None, None, None)
            ]
        );
        Ok(())
    }
}
