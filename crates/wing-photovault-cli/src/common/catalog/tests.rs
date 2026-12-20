use super::*;

#[test]
fn access_modes_preserve_write_permissions_and_host_registration() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.general.db_path = tmp.path().join("catalog.db");
    cfg.host.id = "test-host".into();
    cfg.host.name = "Test host".into();
    drop(Database::create_new(&cfg.general.db_path).unwrap());

    for db in [
        read_only(&cfg),
        preview_or_open(&cfg, true),
        preview_or_register_host(&cfg, true),
    ] {
        assert!(db.unwrap().upsert_host("probe", "Probe", "linux").is_err());
    }
    let count_hosts = || {
        rusqlite::Connection::open_with_flags(
            &cfg.general.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
        .query_row("SELECT count(*) FROM hosts", [], |r| r.get::<_, i64>(0))
        .unwrap()
    };
    assert_eq!(count_hosts(), 0);
    let db = preview_or_open(&cfg, false).unwrap();
    assert_eq!(count_hosts(), 0);
    db.upsert_host("probe", "Probe", "linux").unwrap();
    drop(db);
    assert_eq!(count_hosts(), 1);
    drop(preview_or_register_host(&cfg, false).unwrap());
    assert_eq!(count_hosts(), 2);
}
