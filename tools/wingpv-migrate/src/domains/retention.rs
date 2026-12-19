use super::*;
use rusqlite::types::Value;

pub(super) struct Retention;

const KINDS: [&str; 2] = ["trash", "quarantine"];

fn projection(kind: &str, source: bool) -> String {
    if !source {
        let active = if kind == "trash" {
            "trashed"
        } else {
            "quarantined"
        };
        return format!("SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,held_path,hash_algo,hash_hex,bytes,reason,last_copy,coalesce(outcome,'{active}'),entered,expires,restored,deleted FROM retention_history WHERE kind='{kind}' ORDER BY legacy_id");
    }
    if kind == "trash" {
        "SELECT id,file_id,asset_id,content_id,orig_storage_id,orig_rel_path,orig_role,trash_path,hash_algo,hash_hex,byte_size,reason,is_last_copy,status,trashed_at,expires_at,restored_at,deleted_at FROM trash_records ORDER BY id".into()
    } else {
        "SELECT id,file_id,asset_id,content_id,orig_storage_id,orig_rel_path,orig_role,quarantine_path,hash_algo,hash_hex,byte_size,reason,NULL,status,quarantined_at,NULL,restored_at,NULL FROM quarantine_records ORDER BY id".into()
    }
}

fn values(row: &rusqlite::Row<'_>, kind: &str, source: bool) -> MigrationResult<Vec<Value>> {
    let mut v = (0..18)
        .map(|i| row.get(i))
        .collect::<rusqlite::Result<Vec<Value>>>()
        .map_err(map_sqlite(MigrationStage::ConvertDomains))?;
    if source {
        let id = row
            .get::<_, i64>(0)
            .map_err(map_sqlite(MigrationStage::ConvertDomains))?
            .to_string();
        for (i, col) in [
            (14, "entered"),
            (15, "expires"),
            (16, "restored"),
            (17, "deleted"),
        ] {
            let raw: Option<String> = row
                .get(i)
                .map_err(map_sqlite(MigrationStage::ConvertDomains))?;
            v[i] = parse_opt_ts(kind, col, &id, raw.as_deref())?.into();
        }
    }
    Ok(v)
}

impl MigrationDomain for Retention {
    fn id(&self) -> &'static str {
        "D9_retention"
    }
    fn label(&self) -> &'static str {
        "Retention history and active entities"
    }
    fn status(&self) -> DomainStatus {
        DomainStatus::Implemented
    }
    fn convert(&self, ctx: &mut ConvertContext<'_>) -> MigrationResult<(u64, Vec<String>)> {
        let stage = MigrationStage::ConvertDomains;
        let mut count = 0;
        for kind in KINDS {
            let table = format!("{kind}_records");
            let mut high = read_sqlite_sequence_opt(ctx.src, &table, stage)?
                .unwrap_or(0)
                .max(0);
            let mut stmt = ctx
                .src
                .prepare(&projection(kind, true))
                .map_err(map_sqlite(stage))?;
            let mut rows = stmt.query([]).map_err(map_sqlite(stage))?;
            while let Some(row) = rows.next().map_err(map_sqlite(stage))? {
                let mut v = values(row, kind, true)?;
                high = high.max(row.get(0).map_err(map_sqlite(stage))?);
                let status: String = row.get(13).map_err(map_sqlite(stage))?;
                if (kind == "trash" && status == "trashed")
                    || (kind == "quarantine" && status == "quarantined")
                {
                    v[13] = Value::Null;
                }
                ctx.dst.execute(&format!("INSERT INTO retention_history(kind,legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,held_path,hash_algo,hash_hex,bytes,reason,last_copy,outcome,entered,expires,restored,deleted) VALUES ('{kind}',?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"),rusqlite::params_from_iter(v)).map_err(map_sqlite(stage))?;
                count += 1;
            }
            ctx.dst.execute("INSERT INTO catalog_meta(key,value,updated_at) SELECT ?1,?2,updated_at FROM catalog_meta WHERE key='schema_version'",params![format!("retention_seq.{kind}"),high.to_string()]).map_err(map_sqlite(stage))?;
        }
        let invalid: Option<i64> = ctx.dst.query_row(
            "SELECT h.event_id FROM retention_history h LEFT JOIN contents c ON h.source_content=c.id
             WHERE h.outcome IS NULL AND (c.id IS NULL OR h.bytes<>c.byte_size
                OR h.hash_algo<>c.hash_algo OR h.hash_hex<>c.hash_hex) LIMIT 1",
            [], |r| r.get(0)).optional().map_err(map_sqlite(stage))?;
        if let Some(event) = invalid {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::ConversionFailure {
                    location: RowLocation::new(
                        "retention_history",
                        "source_content",
                        event.to_string(),
                    ),
                    reason: "active retention does not match content identity".into(),
                },
            ));
        }
        ctx.dst.execute("INSERT INTO retained(event_id,storage_key,held_path,asset_id,content_id,restore_role)
          SELECT h.event_id,s.storage_key,h.held_path,h.source_asset,h.source_content,h.original_role FROM retention_history h LEFT JOIN storage_config s ON s.id=h.storage WHERE h.outcome IS NULL",[]).map_err(map_sqlite(stage))?;
        Ok((count, vec![]))
    }
    fn verify(&self, ctx: &VerifyContext<'_>) -> MigrationResult<Vec<String>> {
        let stage = MigrationStage::VerifyTarget;
        for kind in KINDS {
            let mut a = ctx
                .src
                .prepare(&projection(kind, true))
                .map_err(map_sqlite(stage))?;
            let mut b = ctx
                .dst
                .prepare(&projection(kind, false))
                .map_err(map_sqlite(stage))?;
            let mut src = a.query([]).map_err(map_sqlite(stage))?;
            let mut dst = b.query([]).map_err(map_sqlite(stage))?;
            loop {
                match (
                    src.next().map_err(map_sqlite(stage))?,
                    dst.next().map_err(map_sqlite(stage))?,
                ) {
                    (None, None) => break,
                    (Some(s), Some(d)) if values(s, kind, true)? == values(d, kind, false)? => (),
                    _ => {
                        return Err(verify_err(
                            self.id(),
                            format!("{kind} history reconstruction mismatch"),
                        ))
                    }
                }
            }
        }
        Ok(vec!["trash and quarantine reconstructed".into()])
    }
}
