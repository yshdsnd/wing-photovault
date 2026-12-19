use super::*;
use rusqlite::types::ValueRef;
use wing_photovault_db::repo::CatalogStore;
use wing_photovault_migrate::snapshot::{capture_source_snapshot, open_immutable_read_only};
use wing_photovault_migrate::{migrate_v10_to_v11, MigrationHooks, MigrationOptions};

fn compare_rows(a: &Connection, b: &Connection, table: &str, sql: &str) -> Result<()> {
    let mut left = a.prepare(sql)?;
    let mut right = b.prepare(sql)?;
    if left.column_names() != right.column_names() {
        return Err(format!("{table}: columns differ").into());
    }
    let names: Vec<String> = left.column_names().into_iter().map(String::from).collect();
    let mut expected = left.query([])?;
    let mut actual = right.query([])?;
    for n in 1.. {
        match (expected.next()?, actual.next()?) {
            (None, None) => break,
            (Some(x), Some(y)) => {
                for (i, name) in names.iter().enumerate() {
                    let l = x.get_ref(i)?;
                    let r = y.get_ref(i)?;
                    let equal = match (l, r) {
                        (ValueRef::Real(a), ValueRef::Real(b)) => a.to_bits() == b.to_bits(),
                        _ => l == r,
                    };
                    if !equal {
                        return Err(format!("{table}.{name}: mismatch at sorted row {n}").into());
                    }
                }
            }
            _ => return Err(format!("{table}: row count mismatch at {n}").into()),
        }
    }
    Ok(())
}

fn compare_tables(a: &Connection, b: &Connection, merged: bool) -> Result<()> {
    compare_rows(
        a,
        b,
        "sqlite_schema",
        "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name",
    )?;
    // Names come only from a freshly generated reference, never the untrusted candidate.
    let mut tables =
        a.prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?;
    for table in tables.query_map([], |r| r.get::<_, String>(0))? {
        let table = table?;
        let sql=match table.as_str(){
            "metadata_overrides" if merged => "SELECT asset_id,field,origin,value_json,
                CASE WHEN asset_id IN (SELECT asset_id FROM asset_redirects) AND origin='legacy'
                THEN NULL ELSE updated_at END AS updated_at FROM metadata_overrides ORDER BY asset_id,field,origin".into(),
            "assets" if merged => {
                // D4 recomputes the target metadata with a fresh clock timestamp.
                let mut stmt=a.prepare("SELECT name FROM pragma_table_info('assets') ORDER BY cid")?;
                let columns=stmt.query_map([],|r|r.get::<_,String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?.join(",");
                let columns=columns.replace("updated_at",
                    "CASE WHEN id IN (SELECT asset_id FROM asset_redirects) THEN NULL ELSE updated_at END AS updated_at");
                format!("SELECT {columns} FROM assets ORDER BY id")
            }
            "schema_migrations"=>"SELECT version,name FROM schema_migrations ORDER BY version".into(),
            "catalog_meta"=>format!("SELECT key,value,CASE WHEN key IN ('schema_version','retention_seq.trash','retention_seq.quarantine' {}) THEN NULL ELSE updated_at END AS updated_at FROM catalog_meta ORDER BY key",if merged {",'catalog_generation'"}else{""}),
            "sqlite_sequence"=>"SELECT name,seq FROM sqlite_sequence ORDER BY name,seq".into(),
            _=>{
                let mut keys=a.prepare("SELECT name FROM pragma_table_info(?1) WHERE pk>0 ORDER BY pk")?;
                let order=keys.query_map([&table],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                if order.is_empty(){return Err(format!("{table}: no comparison key").into())}
                format!("SELECT * FROM {table} ORDER BY {}",order.join(","))
            }
        };
        compare_rows(a, b, &table, &sql).map_err(|e| format!("{table}: {e}"))?;
    }
    Ok(())
}

fn high_water(src: &Connection, table: &str) -> rusqlite::Result<i64> {
    src.query_row(
        &format!(
            "SELECT max(coalesce((SELECT seq FROM sqlite_sequence WHERE name=?1),0),
               coalesce(max(id),0)) FROM {table}"
        ),
        [table],
        |r| r.get(0),
    )
}

// Exercise SQLite's allocator on a disposable copy, including deleted IDs.
fn probe_ids(path: &Path, src: &Connection) -> Result<()> {
    let mut c = Connection::open(path)?;
    let (trash, quarantine) = CatalogStore::probe_retention_ids(&mut c)?;
    for (table, next) in [("trash_records", trash), ("quarantine_records", quarantine)] {
        if next <= high_water(src, table)? {
            return Err(format!("{table}: legacy id reused").into());
        }
    }
    let tx = c.transaction()?;
    // A catalog can be empty. Supply a temporary parent even in that case.
    tx.execute(
        "INSERT INTO storage_config(id,media_type,tier,created_at,updated_at,retired)
                VALUES(hex(randomblob(32)),'test','test',0,0,0)",
        [],
    )?;
    for (old,sql) in [
        ("assets","INSERT INTO assets(created_at,updated_at,public_id)
                   VALUES(0,0,hex(randomblob(32)))"),
        ("contents","INSERT INTO contents(hash_algo,hash_hex,byte_size,media_kind,format,created_at)
                     VALUES('probe',hex(randomblob(32)),0,'photo','jpg',0)"),
        ("scan_runs","INSERT INTO scan_runs(started_at,mode,status) VALUES(0,'probe','done')"),
        ("files","INSERT INTO files(storage_key,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,created_at,updated_at)
                  SELECT storage_key,hex(randomblob(32)),'probe.jpg','probe','jpg',0,0,0,0 FROM storage_config LIMIT 1"),
        ("operation_journal","INSERT INTO journal_history(op_group_id,op_type,state,created_at,updated_at)
                              VALUES('probe','probe','committed',0,0)")
    ] {
        let high=high_water(src,old)?;
        if tx.execute(sql,[])?!=1 || tx.last_insert_rowid()<=high {
            return Err(format!("{old}: next id must exceed {high}").into())
        }
    }
    tx.rollback()?;
    Ok(())
}

pub(super) fn verify(src: &Path, dst: &Path, merges: &[(i64, i64)]) -> Result<(i64, i64)> {
    let work = tempfile::tempdir()?;
    let reference = work.path().join("expected.db");
    let copy = work.path().join("probe.db");
    let snapshot = capture_source_snapshot(src, work.path())?;
    let old = open_immutable_read_only(&snapshot.snapshot_path, MigrationStage::ValidateSource)?;
    let old_gen: String = old.query_row(
        "SELECT value FROM catalog_meta WHERE key='catalog_generation'",
        [],
        |r| r.get(0),
    )?;
    let mut options = MigrationOptions::new(&snapshot.snapshot_path, &reference);
    options.merges = merges.to_vec();
    migrate_v10_to_v11(&options, &mut MigrationHooks::default())?;
    let target = CatalogStore::open_snapshot_read_only(dst)?;
    if !target.integrity_check()?.is_empty() || !target.foreign_key_check()?.is_empty() {
        return Err("v11 integrity or foreign key failure".into());
    }
    let a = open_immutable_read_only(&reference, MigrationStage::VerifyTarget)?;
    let b = open_immutable_read_only(dst, MigrationStage::VerifyTarget)?;
    compare_tables(&a, &b, !merges.is_empty())?;
    let mut ids = old.prepare("SELECT id,public_id FROM assets")?;
    let mut rows = ids.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let public: String = row.get(1)?;
        let by_id = target
            .resolve_asset_by_id(id)?
            .ok_or("unresolved asset id")?;
        let by_public = target
            .resolve_asset_by_public_id(&public)?
            .ok_or("unresolved public id")?;
        if by_id.asset.id != by_public.asset.id {
            return Err(format!("assets {id}: inconsistent public resolution").into());
        }
    }
    let readiness = target.check_migration_readiness()?;
    if !readiness.ready {
        return Err(format!("journal not ready: {:?}", readiness.blocking_reasons).into());
    }
    checkpoint("reading");
    let expected = CatalogStore::open_snapshot_read_only(&reference)?;
    let summaries = |db: &CatalogStore| -> Result<serde_json::Value> {
        Ok(serde_json::to_value((
            db.status(None)?,
            db.stats(None)?,
            db.storage_coverage_matrix()?,
        ))?)
    };
    if summaries(&target)? != summaries(&expected)? {
        return Err("status/stats/coverage mismatch".into());
    }
    fs::copy(dst, &copy)?;
    probe_ids(&copy, &old)?;
    Ok((old_gen.parse()?, target.catalog_generation()?))
}
