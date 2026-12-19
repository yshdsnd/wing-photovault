//! Optional scan acceleration. No paths read from a catalog are opened.
use crate::{snapshot, v10};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde_json::{json, Value};
use std::path::Path;
use wing_photovault_db::Database;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn rows(db: &Connection, sql: &str) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(sql)?;
    let values = stmt.query_map([], |row| {
        let text: String = row.get(0)?;
        Ok(text)
    })?;
    values.map(|v| Ok(serde_json::from_str(&v?)?)).collect()
}

pub fn import_catalog(src: &Path, dst: &Path, dry_run: bool) -> Result<Value> {
    import_with_progress(src, dst, dry_run, |_| {})
}

pub fn import_with_progress(
    src: &Path,
    dst: &Path,
    dry_run: bool,
    mut progress: impl FnMut(String),
) -> Result<Value> {
    progress("[1/6] 入出力ファイルを確認中".into());
    if same_file::is_same_file(src, dst)? {
        return Err("source and destination must be distinct".into());
    }
    let original = snapshot::fingerprint_source(src)?;
    if original.journal.exists {
        return Err("旧DBに -journal が残っています。手動で削除せず、旧アプリで復旧して正常終了してください。".into());
    }
    let dest = snapshot::fingerprint_source(dst)?;
    if dest.wal.exists || dest.shm.exists || dest.journal.exists {
        return Err("新DBに付随ファイルが残っています。新DBを使うアプリを終了し、空の新DBを指定してください。".into());
    }
    Database::validate_candidate(dst)?;
    progress("[2/6] 旧DBの一時コピーを作成し、WALの反映と整合性を確認中".into());
    let work = tempfile::tempdir()?;
    let source = snapshot::copy_catalog(src, &original, work.path())?;
    let input = snapshot::open_immutable_read_only(&source)?;
    v10::validate_import_source(&input)?;
    drop(input);

    let target = if dry_run {
        let copy = work.path().join("preview.db");
        std::fs::copy(dst, &copy)?;
        copy
    } else {
        dst.canonicalize()?
    };
    let mut db = Connection::open_with_flags(
        target,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
    db.execute(
        "ATTACH DATABASE ?1 AS old",
        [snapshot::immutable_uri(&source)?],
    )?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let occupied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.files UNION ALL SELECT 1 FROM main.contents
            UNION ALL SELECT 1 FROM main.assets UNION ALL SELECT 1 FROM main.scan_runs
            UNION ALL SELECT 1 FROM main.journal_history UNION ALL SELECT 1 FROM main.retention_history
            UNION ALL SELECT 1 FROM main.source_migrations UNION ALL SELECT 1 FROM main.asset_redirects
            UNION ALL SELECT 1 FROM main.legacy_location)",[],|r|r.get(0))?;
    if occupied {
        return Err("destination must be an empty db init catalog".into());
    }
    progress("[3/6] 取り込み対象と保留項目を抽出中".into());
    tx.execute_batch(include_str!("import_plan.sql"))?;
    let candidates: i64 =
        tx.query_row("SELECT count(*) FROM plan WHERE reason IS NULL", [], |r| {
            r.get(0)
        })?;
    progress(format!("[4/6] ファイル {candidates} 件のデータを登録中"));
    tx.execute_batch(include_str!("import_data.sql"))?;
    progress("[5/6] 登録結果を検査しレポートを作成中".into());
    if tx.prepare("PRAGMA main.foreign_key_check")?.exists([])? {
        return Err("import would leave invalid references".into());
    }
    let integrity: String = tx.query_row("PRAGMA main.quick_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(integrity.into());
    }
    let report = json!({
        "dry_run":dry_run,
        "unconfirmed":tx.query_row("SELECT count(*) FROM main.files",[],|r|r.get::<_,i64>(0))?,
        "scan":rows(&tx,"SELECT json_object('storage',storage_id,'reason',coalesce(reason,'confirm'),'files',count(*))
            FROM plan GROUP BY storage_id,reason ORDER BY storage_id,reason")?,
        "rescan":rows(&tx,"SELECT json_object('storage',storage_id,'path',rel_path,'reason',reason) FROM plan WHERE reason IS NOT NULL ORDER BY storage_id,rel_path")?,
        "pending":rows(&tx,"SELECT json_object('id',id,'state',state,'src_storage',src_storage_id,'src_path',src_rel_path,
            'dst_storage',dst_storage_id,'dst_path',dst_rel_path) FROM pending ORDER BY id")?,
        "retained":rows(&tx,"SELECT json_object('kind','trash','storage',orig_storage_id,'path',trash_path) FROM old.trash_records WHERE status='trashed'
            UNION ALL SELECT json_object('kind','quarantine','storage',orig_storage_id,'path',quarantine_path) FROM old.quarantine_records WHERE status='quarantined'")?
    });
    progress("[6/6] 旧DBが変更されていないことを確認中".into());
    snapshot::verify_source_unchanged(src, &original)?;
    tx.commit()?;
    let label = if dry_run {
        "予行完了"
    } else {
        "インポート完了"
    };
    progress(format!(
        "{label}  実在確認待ち {} 件 / 保留 {} 件",
        report["unconfirmed"],
        report["rescan"].as_array().unwrap().len()
    ));
    Ok(report)
}
