//! Scratch schema construction and row-by-row verification for DB benchmarks.
use rusqlite::Connection;
use std::error::Error;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Default)]
pub struct Layout {
    pub storage: bool,
    pub hash: bool,
    pub utc: bool,
    pub capture: bool,
    pub memberships: bool,
    pub keep_catalog_time: bool,
}

pub fn build(schema: &Connection, db: &Connection, mode: usize, layout: Layout) -> Result<()> {
    db.execute_batch(
        "PRAGMA foreign_keys=OFF; PRAGMA journal_mode=WAL;
        PRAGMA synchronous=NORMAL; PRAGMA cache_size=-32768; BEGIN",
    )?;
    let mut tables=schema.prepare("SELECT name,sql FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY rowid")?;
    let mut rows = tables.query([])?;
    while let Some(row) = rows.next()? {
        let t: String = row.get(0)?;
        let mut ddl: String = row.get(1)?;
        let cols = schema
            .prepare("SELECT name FROM pragma_table_info(?) ORDER BY cid")?
            .query_map([&t], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut names = Vec::new();
        let mut values = Vec::new();
        let mut checks = Vec::new();
        // Keep source rowids for the comparison, including tables with text keys.
        if matches!(
            t.as_str(),
            "storages" | "hosts" | "storage_mounts" | "catalog_meta" | "summary_cache"
        ) {
            names.push("rowid".to_string());
            values.push("s.rowid".to_string());
        }
        if layout.storage && t == "storages" {
            ddl = ddl.replace(
                "TEXT PRIMARY KEY",
                "TEXT NOT NULL UNIQUE, storage_key INTEGER PRIMARY KEY",
            );
        }
        for c in cols {
            names.push(c.clone());
            let storage = layout.storage && c.ends_with("storage_id");
            let blob = layout.hash
                && matches!(
                    c.as_str(),
                    "hash_hex" | "partial_hash" | "expected_hash" | "actual_hash"
                );
            let packed = layout.capture && c == "captured_at";
            let utc = layout.utc
                && c.ends_with("_at")
                && c != "captured_at"
                && !(layout.keep_catalog_time && t == "catalog_meta");
            if storage || blob || utc || packed {
                let start = ddl.find(&c).ok_or("column missing")?;
                let pos = start + ddl[start..].find("TEXT").ok_or("unexpected affinity")?;
                ddl.replace_range(pos..pos + 4, if blob { "BLOB" } else { "INTEGER" });
            }
            if storage {
                values.push(format!("(SELECT rowid FROM src.storages WHERE id=s.{c})"));
                checks.push(format!(
                    "(SELECT id FROM main.storages WHERE storage_key=d.{c}) IS s.{c}"
                ));
            } else if utc || packed {
                let codec = if utc { "utc" } else { "civil" };
                values.push(format!("encode_{codec}(s.{c})"));
                checks.push(format!("decode_{codec}(d.{c}) IS s.{c}"));
            } else if blob {
                values.push(format!("unhex(s.{c})"));
                checks.push(format!(
                    "CASE WHEN d.{c} IS NOT NULL THEN lower(hex(d.{c})) END IS s.{c}"
                ));
            } else {
                values.push(format!("s.{c}"));
                checks.push(format!("d.{c} IS s.{c}"));
            }
        }
        if layout.storage {
            ddl = ddl.replace(
                "REFERENCES storages(id)",
                "REFERENCES storages(storage_key)",
            );
        }
        if layout.memberships && t == "files" {
            let end = ddl.rfind(')').ok_or("invalid files DDL")?;
            ddl.insert_str(
                end,
                ", FOREIGN KEY(asset_id,content_id) REFERENCES asset_contents(asset_id,content_id) ON UPDATE CASCADE",
            );
        }
        db.execute_batch(&ddl)?;
        db.execute_batch(&format!(
            "INSERT INTO main.{t}({}) SELECT {} FROM src.{t} s ORDER BY s.rowid",
            names.join(","),
            values.join(",")
        ))?;
        let valid: bool = db.query_row(
            &format!(
                "SELECT (SELECT count(*) FROM main.{t})=(SELECT count(*) FROM src.{t})
            AND NOT EXISTS(SELECT 1 FROM src.{t} s LEFT JOIN main.{t} d ON d.rowid=s.rowid
            WHERE d.rowid IS NULL OR NOT ({}))",
                checks.join(" AND ")
            ),
            [],
            |r| r.get(0),
        )?;
        if !valid {
            return Err(format!("round-trip mismatch: {t}").into());
        }
    }
    for sql in schema
        .prepare(
            "SELECT sql FROM sqlite_schema WHERE type='index' AND sql IS NOT NULL ORDER BY rowid",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
    {
        let sql = sql?;
        // Preserve content-only lookups and cover both keys during ON UPDATE CASCADE.
        if layout.memberships && sql.starts_with("CREATE INDEX idx_files_content_id ON ") {
            db.execute_batch("CREATE INDEX idx_files_content_id ON files(content_id,asset_id)")?;
        } else {
            db.execute_batch(&sql)?;
        }
    }
    if layout.memberships {
        db.execute_batch(include_str!("memberships.sql"))?;
    }
    // Preserve AUTOINCREMENT high-water marks even after deletion of the last row.
    db.execute_batch(
        "DELETE FROM main.sqlite_sequence;
        INSERT INTO main.sqlite_sequence(name,seq) SELECT name,seq FROM src.sqlite_sequence;",
    )?;
    db.execute_batch(
        "COMMIT; PRAGMA wal_checkpoint(TRUNCATE); DETACH src; PRAGMA foreign_keys=ON",
    )?;
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("invalid references".into());
    }
    let mut sizes = db.prepare("SELECT name,pgsize FROM dbstat WHERE aggregate=1 ORDER BY name")?;
    let mut rows = sizes.query([])?;
    while let Some(row) = rows.next()? {
        println!(
            "size,{mode},{},{}",
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?
        );
    }
    let bytes: i64 = db.query_row(
        "SELECT page_count*page_size FROM pragma_page_count,pragma_page_size",
        [],
        |r| r.get(0),
    )?;
    println!("bytes,{mode},{bytes}");
    Ok(())
}
