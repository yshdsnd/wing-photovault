//! B10 offline migration rehearsal. Output is deliberately incompatible with the v10 CLI.
#[path = "support/integrate.rs"]
mod integrate;
#[path = "support/metadata.rs"]
mod metadata;
#[path = "support/recovery.rs"]
mod recovery;
#[path = "support/representatives.rs"]
mod representatives;
mod support;
#[path = "support/video.rs"]
mod video;
use chrono::{DateTime, Utc};
use rusqlite::{functions::FunctionFlags, Connection};
use std::{fs, path::Path};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn stamp(n: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(n).to_rfc3339()
}
fn nanos(s: &str) -> Option<i64> {
    let n = DateTime::parse_from_rfc3339(s)
        .ok()?
        .timestamp_nanos_opt()?;
    (stamp(n) == s).then_some(n)
}
fn gate(db: &Connection) -> Result<()> {
    if db.query_row("SELECT max(version) FROM schema_migrations", [], |r| {
        r.get::<_, i64>(0)
    })? != 10
    {
        return Err("expected v10".into());
    }
    if db.prepare("SELECT 1 FROM operation_journal WHERE state NOT IN ('committed','failed','rolled_back','resolved','ignored') LIMIT 1")?.exists([])?{
 return Err("unfinished operation: recover before converting".into());
 }
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("invalid source references".into());
    }
    Ok(())
}
fn check(db: &Connection) -> Result<()> {
    if db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? != "ok" {
        return Err("integrity check failed".into());
    }
    Ok(())
}
fn convert(src: &Path, out: &Path, rehearse: bool) -> Result<()> {
    run_conversion(src, out, rehearse, false)
}
fn run_conversion(src: &Path, out: &Path, rehearse: bool, switch: bool) -> Result<()> {
    if !src.is_absolute()
        || !src.is_file()
        || !out.is_absolute()
        || out.extension().and_then(|s| s.to_str()) != Some("b10")
    {
        return Err("expected absolute snapshot and new .b10 paths".into());
    }
    for path in [src, out] {
        recovery::standalone(path)?;
    }
    if out.try_exists()? {
        return Err("output exists".into());
    }
    let parent = out.parent().ok_or("missing output directory")?;
    let dir = tempfile::tempdir_in(parent)?;
    let input = dir.path().join("snapshot.db");
    fs::copy(src, &input)?;
    let fingerprint = recovery::digest(&input)?;
    let old = dir.path().join("rollback.db");
    if switch {
        fs::copy(&input, &old)?;
    }
    let mut schema = Connection::open_in_memory()?;
    wing_photovault_db::migrations::run_migrations(&mut schema)?;
    {
        let db = Connection::open(&input)?;
        gate(&db)?;
        check(&db)?;
        let objects = |conn: &Connection| -> rusqlite::Result<Vec<(String, String, String)>> {
            let mut stmt=conn.prepare("SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY type,name")?;
            let items = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect();
            items
        };
        if objects(&db)? != objects(&schema)? {
            return Err("unexpected v10 schema".into());
        }
    }
    let tmp = tempfile::Builder::new()
        .suffix(".db")
        .tempfile_in(dir.path())?
        .into_temp_path();
    {
        let db = Connection::open(&tmp)?;
        db.execute("ATTACH ? AS src", [input.to_str().ok_or("invalid path")?])?;
        metadata::snapshot(&db)?;
        if rehearse {
            db.execute_batch("DETACH src")?;
            video::prepare_video_trial(&input)?;
            db.execute("ATTACH ? AS src", [input.to_str().ok_or("invalid path")?])?;
        }
        gate(&db)?;
        if let Some(id)=db.prepare("SELECT content_id FROM (
 SELECT asset_id,content_id FROM src.files UNION ALL SELECT asset_id,content_id FROM src.trash_records WHERE status='trashed'
 UNION ALL SELECT asset_id,content_id FROM src.quarantine_records WHERE status='quarantined')
 WHERE asset_id IS NOT NULL AND content_id IS NOT NULL GROUP BY content_id HAVING count(DISTINCT asset_id)>1 LIMIT 1")?.query_map([],|r|r.get::<_,i64>(0))?.next(){
 return Err(format!("multiple owners: Content {}",id?).into());
 }
        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        db.create_scalar_function("encode_utc", 1, flags, |ctx| {
            Ok(ctx.get::<Option<String>>(0)?.as_deref().and_then(nanos))
        })?;
        db.create_scalar_function("decode_utc", 1, flags, |ctx| {
            Ok(ctx.get::<Option<i64>>(0)?.map(stamp))
        })?;
        let mut cols=schema.prepare("SELECT t.name,c.name FROM sqlite_schema t JOIN pragma_table_info(t.name) c WHERE t.type='table' AND c.name GLOB '*_at' AND c.name!='captured_at'")?;
        for pair in cols.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (t, c) = pair?;
            // v10 seeds this timestamp with SQLite datetime('now'), without an offset.
            if t == "catalog_meta" {
                continue;
            }
            if db.prepare(&format!("SELECT 1 FROM src.{t} WHERE {c} IS NOT NULL AND encode_utc({c}) IS NULL LIMIT 1"))?.exists([])?{return Err(format!("invalid or noncanonical UTC: {t}.{c}").into());}
        }
        #[cfg(test)]
        if std::env::var_os("WING_TEST_FULL").is_some() {
            db.execute_batch("PRAGMA main.max_page_count=4")?;
        }
        support::build(
            &schema,
            &db,
            10,
            support::Layout {
                storage: true,
                utc: true,
                memberships: true,
                keep_catalog_time: true,
                ..Default::default()
            },
        )?;
        recovery::point("after_build");
        metadata::preserve(&db)?;
        integrate::integrate(&db)?;
        check(&db)?;
        db.close().map_err(|(_, e)| e)?;
    }
    fs::File::options().write(true).open(&tmp)?.sync_all()?;
    if switch {
        recovery::run(
            dir.path(),
            &old,
            &tmp,
            &fingerprint,
            &recovery::digest(&tmp)?,
        )?;
    }
    if recovery::digest(src)? != fingerprint {
        return Err("source changed during conversion".into());
    }
    recovery::standalone(out)?;
    recovery::point("before_publish");
    tmp.persist_noclobber(out)?;
    recovery::point("after_publish");
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() < 3
        || args[3..]
            .iter()
            .any(|v| !matches!(v.as_str(), "--rehearse-v2v" | "--rehearse-switch"))
    {
        return Err("b10 SNAPSHOT NEW.b10 [--rehearse-v2v] [--rehearse-switch]".into());
    }
    let src = Path::new(&args[1]);
    let out = Path::new(&args[2]);
    let video = args[3..].iter().any(|v| v == "--rehearse-v2v");
    if args[3..].iter().any(|v| v == "--rehearse-switch") {
        run_conversion(src, out, video, true)?;
    } else {
        convert(src, out, video)?;
    }
    println!("verified trial,bytes={}", fs::metadata(&args[2])?.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        let mut db = Connection::open(dir.path().join("old.db"))?;
        wing_photovault_db::migrations::run_migrations(&mut db)?;
        db.execute_batch("INSERT INTO storages(id,root_path,media_type,tier,created_at,updated_at) VALUES('s','/','hdd','hot','2020-01-01T00:00:00+00:00','2020-01-01T00:00:00+00:00');
 INSERT INTO assets(id,created_at,updated_at,captured_at) VALUES(1,'2020-01-01T00:00:00+00:00','2020-01-01T00:00:00+00:00','1999-12-31T23:59:59');
 UPDATE sqlite_sequence SET seq=42 WHERE name='assets';")?;
        Ok(dir)
    }
    #[test]
    fn switch_closed_wal_copy_without_creating_sidecars() -> Result<()> {
        let d = fixture()?;
        let old = d.path().join("old.db");
        let new = d.path().join("new.b10");
        Connection::open(&old)?
            .execute_batch("PRAGMA journal_mode=WAL; UPDATE assets SET rating=3")?;
        let before = recovery::digest(&old)?;
        run_conversion(&old, &new, false, true)?;
        assert_eq!(before, recovery::digest(&old)?);
        let wal = d.path().join("old.db-wal");
        fs::write(wal, b"pending")?;
        assert!(recovery::digest(&old).is_err());
        Ok(())
    }
    #[test]
    fn interruption_matrix() -> Result<()> {
        use std::process::Command;
        if let Some(root) = std::env::var_os("WING_CHILD_DIR") {
            let d = Path::new(&root);
            let old = d.join("old.db");
            let new = d.join("new.b10");
            if std::env::var_os("WING_TEST_FULL").is_some() {
                let err = convert(&old, &new, false).unwrap_err();
                assert_eq!(
                    err.downcast_ref::<rusqlite::Error>()
                        .and_then(|e| e.sqlite_error_code()),
                    Some(rusqlite::ErrorCode::DiskFull)
                );
                return Ok(());
            }
            if let Ok(target) = std::env::var("WING_SWITCH_TARGET") {
                recovery::switch(&d.join("selector.db"), &old, &new, target == "1")?;
            } else {
                convert(&old, &new, false)?;
            }
            panic!("fault point not reached");
        }
        let child = |d: &Path| -> Result<Command> {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args(["--exact", "tests::interruption_matrix"])
                .env("WING_CHILD_DIR", d);
            Ok(cmd)
        };
        for point in ["after_build", "before_publish", "after_publish", "full"] {
            let d = fixture()?;
            let old = d.path().join("old.db");
            let new = d.path().join("new.b10");
            let hash = recovery::digest(&old)?;
            let mut cmd = child(d.path())?;
            if point == "full" {
                cmd.env("WING_TEST_FULL", "1");
            } else {
                cmd.env("WING_TEST_CRASH", point);
            }
            let result = cmd.output()?;
            assert_eq!(
                result.status.code(),
                Some(if point == "full" { 0 } else { 73 }),
                "{point}: {}",
                String::from_utf8_lossy(&result.stdout)
            );
            assert_eq!(new.exists(), point == "after_publish");
            if new.exists() {
                assert!(convert(&old, &new, false).is_err());
            } else {
                convert(&old, &new, false)?;
            }
            check(&Connection::open(&new)?)?;
            assert_eq!(hash, recovery::digest(&old)?);
        }
        let d = fixture()?;
        let old = d.path().join("old.db");
        let new = d.path().join("new.b10");
        let selector = d.path().join("selector.db");
        convert(&old, &new, false)?;
        recovery::initialize(
            &selector,
            &recovery::digest(&old)?,
            &recovery::digest(&new)?,
        )?;
        for target in [true, false] {
            for point in ["before_commit", "after_commit"] {
                let result = child(d.path())?
                    .env("WING_SWITCH_TARGET", if target { "1" } else { "0" })
                    .env("WING_TEST_CRASH", point)
                    .output()?;
                assert_eq!(result.status.code(), Some(73));
                assert_eq!(
                    recovery::active(&selector)?,
                    if point == "before_commit" {
                        !target
                    } else {
                        target
                    }
                );
            }
        }
        Ok(())
    }
    #[test]
    fn refuse_stale_switch_and_rollback() -> Result<()> {
        let d = fixture()?;
        let old = d.path().join("old.db");
        let new = d.path().join("new.b10");
        let selector = d.path().join("selector.db");
        convert(&old, &new, false)?;
        recovery::initialize(
            &selector,
            &recovery::digest(&old)?,
            &recovery::digest(&new)?,
        )?;
        recovery::switch(&selector, &old, &new, true)?;
        Connection::open(&new)?.execute_batch("UPDATE assets SET rating=5")?;
        assert!(recovery::switch(&selector, &old, &new, false).is_err());
        assert!(recovery::active(&selector)?);
        let second = d.path().join("second.db");
        recovery::initialize(&second, &recovery::digest(&old)?, &recovery::digest(&new)?)?;
        Connection::open(&old)?.execute_batch("INSERT INTO operation_journal(op_group_id,op_type,state,created_at,updated_at) VALUES('g','backup','planned','','')")?;
        assert!(recovery::switch(&second, &old, &new, true)
            .unwrap_err()
            .to_string()
            .contains("unfinished"));
        assert!(!recovery::active(&second)?);
        Ok(())
    }
    #[test]
    fn preserve_corrections_and_offset_provenance() -> Result<()> {
        let d = fixture()?;
        let src = d.path().join("old.db");
        let out = d.path().join("new.b10");
        Connection::open(&src)?.execute_batch(r#"
        UPDATE assets SET lens_model='corrected',rating=5,captured_subsec='08';
        INSERT INTO contents(id,hash_algo,hash_hex,byte_size,media_kind,format,created_at)
        SELECT 1,'x','a',10,'image','jpg',created_at FROM assets;
        INSERT INTO files(storage_id,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,asset_id,content_id,role,created_at,updated_at)
        SELECT 's','a','a','a','jpg',10,0,1,1,'original',created_at,updated_at FROM assets;
        INSERT INTO content_metadata(content_id,extractor,captured_at,captured_subsec,lens_model,raw_json,extracted_at)
        SELECT 1,'test',captured_at,'07','raw','{"DateTimeOriginal":"1999:12:31 23:59:59","SubSecTimeOriginal":"07","OffsetTimeOriginal":"+09:00"}',created_at FROM assets;"#)?;
        convert(&src, &out, false)?;
        let db = Connection::open(out)?;
        assert!(db.prepare("SELECT 1 FROM effective_capture e JOIN assets a USING(id) JOIN resolved r USING(id)
        WHERE a.rating=5 AND a.lens_model='corrected' AND r.lens_model='raw' AND e.captured_subsec='08'
        AND e.captured_offset_minutes IS NULL AND r.captured_offset_minutes=540")?.exists([])?);
        db.execute_batch("UPDATE assets SET captured_subsec='07'")?;
        assert_eq!(
            db.query_row(
                "SELECT captured_offset_minutes FROM effective_capture",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            540
        );
        Ok(())
    }
    #[test]
    fn redirect_requires_unanimous_ownership() -> Result<()> {
        let d = fixture()?;
        let db = Connection::open(d.path().join("old.db"))?;
        db.execute_batch(
            "UPDATE assets SET public_id='current';
        INSERT INTO assets(id,public_id,created_at,updated_at) VALUES(2,'other','','');
        CREATE TEMP TABLE original_assets AS SELECT * FROM assets;
        INSERT INTO original_assets(id,public_id,rating,lens_model) VALUES(3,'old',5,'edited');
        CREATE TEMP TABLE original_members(asset_id INTEGER,content_id INTEGER);
        INSERT INTO original_members VALUES(3,1),(3,2);
        INSERT INTO contents(id,hash_algo,hash_hex,byte_size,media_kind,format,created_at) VALUES
        (1,'x','a',10,'image','jpg',''),(2,'x','b',10,'image','jpg','');",
        )?;
        db.execute_batch(include_str!("support/memberships.sql"))?;
        db.execute_batch("INSERT INTO asset_contents VALUES(1,1)")?;
        assert!(metadata::preserve(&db).is_err());
        db.execute_batch("INSERT INTO asset_contents VALUES(2,2)")?;
        assert!(metadata::preserve(&db).is_err());
        db.execute_batch("UPDATE asset_contents SET asset_id=1")?;
        metadata::preserve(&db)?;
        assert!(db
            .prepare(
                "SELECT 1 FROM public_asset_lookup JOIN merged_assets USING(public_id)
        WHERE public_id='old' AND asset_id=1 AND rating=5 AND lens_model='edited'"
            )?
            .exists([])?);
        assert!(db
            .execute("UPDATE assets SET public_id='old' WHERE id=1", [])
            .is_err());
        Ok(())
    }
    #[test]
    fn integrated_lifecycles() -> Result<()> {
        let d = fixture()?;
        let src = d.path().join("old.db");
        let out = d.path().join("trial.b10");
        Connection::open(&src)?.execute_batch("
        INSERT INTO hosts SELECT 'h','host','windows',created_at,updated_at FROM storages;
        INSERT INTO storage_mounts SELECT id,'h',root_path,created_at,updated_at FROM storages;
        INSERT INTO contents(id,hash_algo,hash_hex,byte_size,media_kind,format,created_at)
        SELECT 1,'x','abc',10,'video','mov',created_at FROM storages;
        INSERT INTO trash_records(id,asset_id,content_id,orig_storage_id,orig_rel_path,orig_role,trash_path,hash_algo,hash_hex,byte_size,reason,trashed_at)
        SELECT 1,1,1,id,'p','original','trash/p','x','abc',10,'test',created_at FROM storages;
        INSERT INTO operation_journal(op_group_id,op_type,state,src_storage_id,created_at,updated_at)
        SELECT 'g','backup','committed',id,created_at,updated_at FROM storages;
        UPDATE sqlite_sequence SET seq=50 WHERE name='operation_journal';")?;
        convert(&src, &out, false)?;
        let db = Connection::open(out)?;
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
        for sql in [
            "SELECT count(*) FROM mount_state WHERE identity_state='unknown'",
            "SELECT count(*) FROM restore_plan WHERE observation='unknown' AND destination='unregistered'",
            "SELECT count(*) FROM retention_history WHERE typeof(entered)='integer' AND typeof(storage)='integer'",
            "SELECT count(*) FROM journal_history WHERE typeof(src_storage_id)='integer' AND typeof(created_at)='integer'",
            "SELECT count(*) FROM legacy_sequence WHERE kind='trash_records' AND seq=1"
        ] { assert_eq!(count(sql)?,1); }
        assert!(db
            .execute("UPDATE storage_config SET id='changed'", [])
            .is_err());
        assert!(db.execute("DELETE FROM storage_config", []).is_err());
        db.execute_batch("UPDATE storage_config SET volume_id='v';
        INSERT INTO mount_probe SELECT storage_id,host_id,'probe',1,'online','v' FROM storage_mounts;
        INSERT INTO journal_history(op_group_id,op_type,state,src_storage_id,created_at,updated_at)
        SELECT 'g','backup','planned',storage_key,1,1 FROM storage_config;")?;
        assert_eq!(
            count("SELECT count(*) FROM mount_state WHERE identity_state='verified'")?,
            1
        );
        assert_eq!(count("SELECT id FROM journal_pending")?, 51);
        db.execute_batch(
            "UPDATE storage_config SET retired=1;
        UPDATE journal_history SET state='rolled_back' WHERE id=51;
        UPDATE retention_history SET outcome='deleted',deleted=2;",
        )?;
        for table in [
            "mount_probe",
            "journal_pending",
            "retained",
            "pragma_foreign_key_check",
        ] {
            assert_eq!(count(&format!("SELECT count(*) FROM {table}"))?, 0);
        }
        assert_eq!(count("SELECT count(*) FROM journal_history")?, 2);
        assert_eq!(count("SELECT count(*) FROM retention_history")?, 1);
        Ok(())
    }
    #[test]
    fn no_clobber_and_retry() -> Result<()> {
        let d = fixture()?;
        let src = d.path().join("old.db");
        let out = d.path().join("new.b10");
        let before = fs::read(&src)?;
        convert(&src, &out, false)?;
        assert_eq!(before, fs::read(&src)?);
        assert!(convert(&src, &out, false).is_err());
        let mut db = Connection::open(&out)?;
        assert_eq!(
            db.query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='assets'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            42
        );
        assert_eq!(
            db.query_row("SELECT captured_at FROM assets", [], |r| r
                .get::<_, String>(0))?,
            "1999-12-31T23:59:59"
        );
        assert!(wing_photovault_db::migrations::run_migrations(&mut db).is_err());
        Ok(())
    }
    #[test]
    fn stop_and_restart() -> Result<()> {
        let d = fixture()?;
        let src = d.path().join("old.db");
        let out = d.path().join("new.b10");
        Connection::open(&src)?.execute_batch("INSERT INTO operation_journal(op_group_id,op_type,state,created_at,updated_at) VALUES('g','backup','planned','','')")?;
        assert!(convert(&src, &out, false)
            .unwrap_err()
            .to_string()
            .contains("unfinished"));
        assert!(!out.exists());
        Connection::open(&src)?.execute_batch("DELETE FROM operation_journal;UPDATE assets SET created_at='2300-01-01T00:00:00+00:00'")?;
        assert!(convert(&src, &out, false)
            .unwrap_err()
            .to_string()
            .contains("assets.created_at"));
        assert!(!out.exists());
        Connection::open(&src)?.execute_batch("UPDATE assets SET created_at=updated_at")?;
        convert(&src, &out, false)?;
        Ok(())
    }
    #[test]
    fn reject_irreversible_timestamps() {
        for s in [
            "2020-01-01T00:00:00Z",
            "2020-01-01T00:00:00+09:00",
            "2020-01-01",
            "2300-01-01T00:00:00+00:00",
        ] {
            assert_eq!(nanos(s), None);
        }
    }
}
