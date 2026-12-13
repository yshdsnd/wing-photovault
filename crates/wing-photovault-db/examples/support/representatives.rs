use chrono::NaiveDateTime;
use rusqlite::{functions::FunctionFlags, params, Connection};
use serde_json::Value;
use std::error::Error;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub(super) fn valid_capture(s: &str) -> bool {
    s.len() == 19
        && !s.starts_with("0000")
        && NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").is_ok()
}

pub(super) fn offset(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    if b.len() != 6
        || b[3] != b':'
        || !matches!(b[0], b'+' | b'-')
        || ![1, 2, 4, 5].iter().all(|&i| b[i].is_ascii_digit())
    {
        return None;
    }
    let h = i64::from((b[1] - b'0') * 10 + b[2] - b'0');
    let m = i64::from((b[4] - b'0') * 10 + b[5] - b'0');
    if m >= 60 || h * 60 + m > 840 {
        return None;
    }
    Some(if b[0] == b'-' { -1 } else { 1 } * (h * 60 + m))
}

// v10 can retain stale raw_json after a partial refresh. Require matching original tags.
pub(super) fn recover(json: &Value, date: Option<&str>, sub: Option<&str>) -> Option<i64> {
    let stamp =
        NaiveDateTime::parse_from_str(json.get("DateTimeOriginal")?.as_str()?, "%Y:%m:%d %H:%M:%S")
            .ok()?;
    let date = date?;
    if !valid_capture(date) || stamp.format("%Y-%m-%dT%H:%M:%S").to_string() != date {
        return None;
    }
    let digits = match json.get("SubSecTimeOriginal") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            Some(s.clone())
        }
        Some(v) => Some(v.as_u64()?.to_string()),
    };
    if digits.as_deref() != sub {
        return None;
    }
    offset(json.get("OffsetTimeOriginal")?.as_str()?)
}

pub(super) fn setup(db: &Connection) -> Result<()> {
    db.create_scalar_function(
        "valid_capture",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |r| {
            Ok(r.get::<Option<String>>(0)?
                .is_some_and(|s| valid_capture(&s)))
        },
    )?;
    db.execute_batch(include_str!("representatives.sql"))?;
    Ok(())
}

pub(super) fn recover_all(db: &Connection) -> Result<()> {
    let mut q=db.prepare("SELECT content_id,captured_at,captured_subsec,raw_json FROM content_metadata WHERE raw_json IS NOT NULL")?;
    let mut rows = q.query([])?;
    let mut ins = db.prepare("INSERT INTO capture_offsets VALUES(?,?)")?;
    let (mut total, mut tagged, mut accepted, mut invalid) = (0, 0, 0, 0);
    while let Some(row) = rows.next()? {
        total += 1;
        let Ok(raw) = serde_json::from_str::<Value>(&row.get::<_, String>(3)?) else {
            invalid += 1;
            continue;
        };
        if raw.get("OffsetTimeOriginal").is_none() {
            continue;
        }
        tagged += 1;
        if let Some(minutes) = recover(
            &raw,
            row.get::<_, Option<String>>(1)?.as_deref(),
            row.get::<_, Option<String>>(2)?.as_deref(),
        ) {
            ins.execute(params![row.get::<_, i64>(0)?, minutes])?;
            accepted += 1;
        }
    }
    println!("json,{total},{tagged},{accepted},{invalid}");
    Ok(())
}

pub(super) fn choose(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TEMP TABLE pool AS SELECT * FROM candidates;
        INSERT INTO chosen SELECT asset_id,content_id FROM (
        SELECT asset_id,content_id,row_number() OVER (
            PARTITION BY asset_id ORDER BY derivative ASC,dated DESC,is_raw DESC,
            completeness DESC,hash_algo,hash_hex,content_id
        ) AS rank FROM pool) WHERE rank=1",
    )?;
    Ok(())
}

pub(super) fn refine(db: &Connection) -> Result<()> {
    // Only switch to another original in the same second. Keep the exact
    // subsecond digits when known, and never attach a sibling's offset.
    db.execute_batch(
        "CREATE TEMP TABLE preferred AS
        SELECT asset_id,content_id FROM (
            SELECT p.asset_id,p.content_id,row_number() OVER (
                PARTITION BY p.asset_id ORDER BY
                (m.captured_subsec IS NOT NULL) DESC,
                (o.content_id IS NOT NULL) DESC, p.completeness DESC,
                p.is_raw DESC,p.hash_algo,p.hash_hex,p.content_id
            ) AS rank
            FROM pool p JOIN resolved r ON r.id=p.asset_id
            JOIN content_metadata m ON m.content_id=p.content_id
            LEFT JOIN capture_offsets o ON o.content_id=p.content_id
            WHERE p.derivative=0 AND p.dated=1 AND m.captured_at=r.captured_at
              AND (r.captured_subsec IS NULL OR m.captured_subsec=r.captured_subsec)
              AND (r.camera_model IS NULL OR m.camera_model=r.camera_model)
              AND (r.camera_serial IS NULL OR m.camera_serial=r.camera_serial)
              AND (r.lens_model IS NULL OR m.lens_model=r.lens_model)
        ) WHERE rank=1;
        UPDATE chosen AS c SET content_id=p.content_id FROM preferred p
        WHERE c.asset_id=p.asset_id AND c.content_id<>p.content_id",
    )?;
    println!("switched,{}", db.changes());
    Ok(())
}
