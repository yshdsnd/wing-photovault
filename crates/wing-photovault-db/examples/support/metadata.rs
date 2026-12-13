use super::{representatives, Result};
use rusqlite::Connection;

// Keep the pre-link rows on this connection, not in the source or final file.
pub fn snapshot(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TEMP TABLE original_assets AS SELECT * FROM src.assets;
 CREATE UNIQUE INDEX temp.original_asset_id ON original_assets(id);
 CREATE TEMP TABLE original_members AS
 SELECT asset_id,content_id FROM src.files WHERE asset_id IS NOT NULL
 UNION ALL SELECT asset_id,content_id FROM src.trash_records WHERE status='trashed' AND asset_id IS NOT NULL
 UNION ALL SELECT asset_id,content_id FROM src.quarantine_records WHERE status='quarantined' AND asset_id IS NOT NULL;
 CREATE INDEX temp.original_owner ON original_members(asset_id);")?;
    Ok(())
}
pub fn preserve(db: &Connection) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    // No provenance flag in v10: treat every existing field as potentially edited.
    let cols=tx.prepare("SELECT name FROM pragma_table_info('assets') WHERE name NOT IN ('created_at','updated_at')")?
 .query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let diff = cols
        .iter()
        .map(|c| format!("a.{c} IS NOT o.{c}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    if tx
        .prepare(&format!(
            "SELECT 1 FROM original_assets o JOIN assets a USING(id) WHERE {diff} LIMIT 1"
        ))?
        .exists([])?
    {
        return Err("linking changed existing asset metadata".into());
    }
    tx.execute_batch("CREATE TABLE merged_assets AS SELECT o.* FROM original_assets o
 WHERE NOT EXISTS (SELECT 1 FROM assets a WHERE a.id=o.id);
 CREATE UNIQUE INDEX merged_id ON merged_assets(id);
 CREATE UNIQUE INDEX merged_public ON merged_assets(public_id);
 CREATE TABLE asset_redirects(
    old_id INTEGER PRIMARY KEY REFERENCES merged_assets(id),
    asset_id INTEGER NOT NULL REFERENCES assets(id));
 INSERT INTO asset_redirects
 SELECT m.id,min(ac.asset_id) FROM merged_assets m
 JOIN original_members om ON om.asset_id=m.id
 LEFT JOIN asset_contents ac ON ac.content_id=om.content_id
 GROUP BY m.id HAVING count(*)=count(ac.asset_id) AND count(DISTINCT ac.asset_id)=1;
 CREATE VIEW public_asset_lookup AS
 SELECT public_id,id AS asset_id FROM assets WHERE public_id IS NOT NULL
 UNION ALL SELECT m.public_id,r.asset_id FROM merged_assets m JOIN asset_redirects r ON r.old_id=m.id
 WHERE m.public_id IS NOT NULL;
 CREATE TRIGGER reserved_public_insert BEFORE INSERT ON assets
 WHEN EXISTS(SELECT 1 FROM merged_assets WHERE public_id=NEW.public_id OR id=NEW.id)
 BEGIN SELECT RAISE(ABORT,'reserved asset identity'); END;
 CREATE TRIGGER reserved_public_update BEFORE UPDATE OF public_id,id ON assets
 WHEN EXISTS(SELECT 1 FROM merged_assets WHERE public_id=NEW.public_id OR id=NEW.id)
 BEGIN SELECT RAISE(ABORT,'reserved asset identity'); END;")?;
    if tx
        .prepare(
            "SELECT 1 FROM merged_assets m LEFT JOIN asset_redirects r ON r.old_id=m.id
 WHERE r.old_id IS NULL OR EXISTS(SELECT 1 FROM assets WHERE public_id=m.public_id)",
        )?
        .exists([])?
    {
        return Err("missing or ambiguous asset redirect".into());
    }
    representatives::setup(&tx)?;
    representatives::recover_all(&tx)?;
    representatives::choose(&tx)?;
    representatives::refine(&tx)?;
    tx.execute_batch(
        "DROP VIEW temp.candidates;
 DROP TABLE temp.pool; DROP TABLE temp.preferred; DROP TABLE projected;
 CREATE VIEW effective_capture AS
 SELECT a.id,a.captured_at,a.captured_subsec,r.content_id,
 CASE WHEN a.captured_at=r.captured_at AND a.captured_subsec IS r.captured_subsec
 THEN r.captured_offset_minutes END AS captured_offset_minutes
 FROM assets a JOIN resolved r USING(id);",
    )?;
    for (key,sql) in [
 ("redirects","SELECT count(*) FROM asset_redirects"),
 ("public_ids","SELECT count(*) FROM public_asset_lookup"),
 ("chosen","SELECT count(*) FROM chosen"),
 ("offsets","SELECT count(*) FROM effective_capture WHERE captured_offset_minutes IS NOT NULL"),
 ("date_difference","SELECT count(*) FROM assets a JOIN resolved r USING(id) WHERE a.captured_at IS NOT r.captured_at OR a.captured_subsec IS NOT r.captured_subsec")]{
 println!("{key},{}",tx.query_row(sql,[],|r|r.get::<_,i64>(0))?);
 }
    tx.commit()?;
    Ok(())
}
