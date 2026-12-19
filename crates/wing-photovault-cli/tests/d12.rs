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
    for args in [
        &["db", "backup", "-n"][..],
        &["db", "normalize-lenses", "-n"],
    ] {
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
fn converted_catalog_is_rejected_even_without_external_markers() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("converted.db");
    drop(Database::create_new(&db).unwrap());
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO source_migrations VALUES(1,'v1_initial_schema','2025-01-01')",
            [],
        )
        .unwrap();
    let copy = tmp.path().join("snapshot.db");
    fs::copy(&db, &copy).unwrap();
    for path in [&db, &copy] {
        let before = fs::read(path).unwrap();
        for result in [
            Database::open(path).map(drop),
            Database::open_preview(path).map(drop),
            Database::open_read_only(path).map(drop),
            Database::open_snapshot_read_only(path).map(drop),
            Database::validate_restore_source(path),
        ] {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("legacy converted catalog"));
            assert_eq!(fs::read(path).unwrap(), before);
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(!tmp
                    .path()
                    .join(format!(
                        "{}{suffix}",
                        path.file_name().unwrap().to_string_lossy()
                    ))
                    .exists());
            }
        }
    }
}

#[test]
fn native_readers_cannot_update_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.db");
    drop(Database::create_new(&path).unwrap());
    for open in [Database::open_preview, Database::open_read_only] {
        let db = open(&path).unwrap();
        let generation = db.catalog_generation().unwrap();
        assert!(db.bump_catalog_generation().is_err());
        assert_eq!(db.catalog_generation().unwrap(), generation);
    }
    Database::open(&path)
        .unwrap()
        .bump_catalog_generation()
        .unwrap();
}
