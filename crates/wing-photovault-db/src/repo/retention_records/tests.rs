use super::*;

#[test]
fn historical_quarantine_protects_missing_rows_and_display_does_not_grant_access() {
    let mut db = Database::open_in_memory().unwrap().with_host("unmounted");
    db.conn.execute_batch(
        "INSERT INTO storage_config(storage_key,id,media_type,tier,created_at,updated_at,retired)
             VALUES (1,'hot','ssd','hot',1,1,0);
             INSERT INTO files(id,storage_key,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,
                               role,presence,created_at,updated_at)
             VALUES (1,1,'a.jpg','a.jpg','a','.jpg',5,1,'deleted','missing',1,1),
                    (2,1,'b.jpg','b.jpg','b','.jpg',5,1,'original','missing',1,1);"
    ).unwrap();
    let absolute = std::env::temp_dir().join("held.jpg");
    for (kind, outcome) in [("quarantine", "trashed"), ("trash", "deleted")] {
        db.conn.execute(
            "INSERT INTO retention_history(kind,legacy_id,source_file,source_content,storage,original_path,
                    original_role,held_path,last_copy,hash_algo,hash_hex,bytes,reason,entered,outcome)
                 VALUES (?1,1,1,1,'hot','a.jpg','original',?2,0,'blake3','abc',5,'test',1,?3)",
            params![kind,absolute.to_string_lossy(),outcome]
        ).unwrap();
    }
    assert_eq!(
        db.list_quarantine_for_display(false, None).unwrap()[0].quarantine_path,
        absolute.to_string_lossy()
    );
    assert!(db.list_quarantine_records(false, None).is_err());
    assert!(db.list_trash_records(false, false, "", None).is_err());
    assert_eq!(
        db.list_trash_for_display(false, false, "", None)
            .unwrap()
            .len(),
        1
    );
    for dry_run in [true, false] {
        let report = db
            .prune_missing(
                &PruneMissingFilter {
                    include_unverified: true,
                    ..Default::default()
                },
                dry_run,
            )
            .unwrap();
        assert_eq!((report.matched_files, report.skipped_quarantined), (1, 1));
        assert_eq!(report.deleted_files, u64::from(!dry_run));
    }
    assert!(db
        .get_file_role_and_presence("hot", "a.jpg")
        .unwrap()
        .is_some());
    assert!(db
        .get_file_role_and_presence("hot", "b.jpg")
        .unwrap()
        .is_none());
}
