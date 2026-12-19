use std::{fs, path::Path, process::Command};
use wing_photovault_db::Database;

fn run(config: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_wingpv"))
        .arg("--mini-ui-protocol=1")
        .arg("--config")
        .arg(config)
        .args(["--format", "json"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn generation_matrix_rejects_before_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    let db = dir.path().join("catalog.db");
    fs::write(
        &cfg,
        format!(
            r#"[host]
id="matrix"
name="matrix"
[general]
db_path='{}'
[[storages]]
id="hot"
media="nvme"
tier="hot"
root='{}'
"#,
            db.display(),
            dir.path().display()
        ),
    )
    .unwrap();
    // Protocol mismatches must stop in argument parsing before db init.
    for marker in ["--mini-ui-protocol=2", "--require-v11"] {
        let rejected = Command::new(env!("CARGO_BIN_EXE_wingpv"))
            .arg(marker)
            .arg("--config")
            .arg(&cfg)
            .args(["db", "init"])
            .output()
            .unwrap();
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        assert!(!db.exists());
    }
    let status = run(&cfg, &["db", "status"]);
    assert!(!status.status.success() && !db.exists());
    let init = run(&cfg, &["db", "init"]);
    assert!(init.status.success(), "{init:?}");
    let output = run(&cfg, &["db", "status"]);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 11);
    assert_eq!(value["total_present_files"], 0);
    // Close the live status reader and checkpoint before testing standalone previews.
    drop(Database::open(&db).unwrap());
    let base = fs::read(&db).unwrap();
    for args in [&["db", "backup", "-n"][..], &["db", "normalize-lenses", "-n"]] {
        let out = run(&cfg, args);
        assert!(out.status.success(), "{out:?}");
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["dry_run"], true);
        assert_eq!(fs::read(&db).unwrap(), base);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
    for sql in [
        "PRAGMA user_version=10; UPDATE schema_migrations SET version=10; UPDATE catalog_meta SET value='10' WHERE key='schema_version'",
        "PRAGMA user_version=1003", "PRAGMA user_version=42",
        "UPDATE schema_migrations SET version=10",
        "UPDATE catalog_meta SET value='10' WHERE key='schema_version'",
        "DROP TABLE retained", "corrupt"
    ] {
        fs::write(&db,&base).unwrap();
        if sql=="corrupt"{fs::write(&db,b"not sqlite").unwrap()}else{
            rusqlite::Connection::open(&db).unwrap().execute_batch(sql).unwrap();
        }
        let before=fs::read(&db).unwrap();
        for args in [&["db","status"][..],&["check"],&["db","init"],&["scan","hot"],&["db","backup","-n"],&["db","restore",db.to_str().unwrap(),"-n"],&["db","normalize-lenses","-n"]]{
            let out=run(&cfg,args);
            assert_eq!(out.status.code(),Some(1),"{args:?} {out:?}");
            assert!(out.stdout.is_empty() && !out.stderr.is_empty(),"{out:?}");
            assert_eq!(fs::read(&db).unwrap(),before);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(),2);
        }
    }
}

#[test]
fn cutover_phase_controls_read_and_write_across_connections() {
    use wing_photovault_db::cutover::{identity, Phase, Record};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let src = root.join("old");
    let dst = root.join("next");
    Database::create_new(&dst).unwrap();
    fs::write(
        root.join("next.cutover-gate"),
        serde_json::to_vec(&src).unwrap(),
    )
    .unwrap();
    let selector = rusqlite::Connection::open(root.join("old.cutover")).unwrap();
    selector
        .execute_batch("CREATE TABLE selector(id INTEGER PRIMARY KEY,data TEXT,digest TEXT)")
        .unwrap();
    for phase in [
        Phase::Prepared,
        Phase::ReadOnly,
        Phase::Checked,
        Phase::RolledBack,
        Phase::Writable,
    ] {
        let record = Record {
            phase,
            src: src.clone(),
            dst: dst.clone(),
            candidate_identity: identity(&dst).unwrap(),
            generations: (1, 1),
            evidence: String::new(),
            merges: vec![],
        };
        let data = serde_json::to_string(&record).unwrap();
        let digest = blake3::hash(data.as_bytes()).to_string();
        selector
            .execute(
                "INSERT OR REPLACE INTO selector VALUES(1,?1,?2)",
                [data, digest],
            )
            .unwrap();
        for reader in [Database::open_read_only(&dst), Database::open_preview(&dst)] {
            assert_eq!(reader.is_ok(), record.active() == dst);
            if let Ok(db) = reader {
                let generation = db.catalog_generation().unwrap();
                assert!(db.bump_catalog_generation().is_err());
                assert_eq!(db.catalog_generation().unwrap(), generation);
            }
        }
        if !record.writable() {
            for ext in ["next-wal","next-shm","next-journal"] {
                assert!(!root.join(ext).exists());
            }
        }
        assert_eq!(Database::open(&dst).is_ok(), record.writable());
    }
}
