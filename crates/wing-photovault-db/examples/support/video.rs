use rusqlite::Connection;
use std::{error::Error, path::Path};
use wing_photovault_db::{repo::Database, DerivativeLinkOptions};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

// Run the production APIs only on a disposable v10 copy, never on the input.
pub fn prepare_video_trial(path: &Path) -> Result<()> {
    let mut catalog = Database::open(path)?;
    let db = Connection::open(path)?;
    let storages = db
        .prepare(
            "SELECT DISTINCT storage_id FROM files WHERE role='sidecar'
        AND asset_id IS NULL AND presence='present' ORDER BY storage_id",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for sid in storages {
        let report = catalog.link_sidecar_files(&sid)?;
        println!(
            "sidecars,linked={},conflicts={}",
            report.linked,
            report.conflicts.len()
        );
    }
    let multi: i64 = db.query_row(
        "SELECT count(*) FROM (SELECT content_id FROM files
        WHERE content_id IS NOT NULL GROUP BY content_id HAVING count(DISTINCT asset_id)>1)",
        [],
        |r| r.get(0),
    )?;
    println!("before_video,multi={multi}");
    let opts = DerivativeLinkOptions {
        evidence_contains: Some("v2v:".into()),
        ..Default::default()
    };
    let plan = catalog.plan_derivative_jpegs(&DerivativeLinkOptions {
        dry_run: true,
        ..opts.clone()
    })?;
    let applied = catalog.link_derivative_jpegs(&opts)?;
    assert_eq!(plan.linked_assets, applied.linked_assets);
    println!("video,linked={}", applied.linked_assets);
    Ok(())
}
