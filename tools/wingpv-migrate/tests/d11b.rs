use rusqlite::Connection;
use std::{fs, path::PathBuf, process::Command};
use wing_photovault_migrate::{fixtures::*, migrate_v10_to_v11, MigrationHooks, MigrationOptions};

struct Pair {
    _dir: tempfile::TempDir,
    src: PathBuf,
    dst: PathBuf,
}

impl Pair {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("old.db");
        let dst = dir.path().join("new.db");
        let c = create_empty_canonical_v10(&src).unwrap();
        populate_boundary_v10(&c).unwrap();
        c.execute_batch("INSERT INTO trash_records SELECT 7,30,100,10,'A_ssd','a','original','trash/a',hash_algo,hash_hex,byte_size,'test',1,'trashed','2025-03-05T00:00:00+00:00',NULL,NULL,NULL FROM contents WHERE id=10;
        INSERT INTO quarantine_records SELECT 7,30,100,10,'A_ssd','a','original','quarantine/a',hash_algo,hash_hex,byte_size,'test','trashed','2025-03-04T00:00:00+00:00',NULL FROM contents WHERE id=10;
        UPDATE sqlite_sequence SET seq=90 WHERE name='trash_records';
        UPDATE sqlite_sequence SET seq=80 WHERE name='quarantine_records';").unwrap();
        drop(c);
        migrate_v10_to_v11(
            &MigrationOptions::new(&src, &dst),
            &mut MigrationHooks::default(),
        )
        .unwrap();
        Self {
            _dir: dir,
            src,
            dst,
        }
    }
    fn command(&self, action: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wingpv-cutover"));
        cmd.arg(action).arg(&self.src);
        if action == "prepare" {
            cmd.arg(&self.dst);
        }
        cmd
    }
    fn run(&self, action: &str, ok: bool) -> String {
        let out = self.command(action).output().unwrap();
        assert_eq!(out.status.success(), ok, "{action}: {out:?}");
        String::from_utf8(if ok { out.stdout } else { out.stderr }).unwrap()
    }
    fn phase(&self, phase: &str) {
        let r: serde_json::Value = serde_json::from_str(&self.run("status", true)).unwrap();
        assert_eq!(r["phase"], phase);
        assert_eq!(r["writable"], phase == "Writable");
        let p = if matches!(phase, "Prepared" | "RolledBack") {
            &self.src
        } else {
            &self.dst
        };
        assert_eq!(
            PathBuf::from(r["active"].as_str().unwrap()),
            p.canonicalize().unwrap()
        );
    }
}

#[test]
fn restart_and_resume() {
    let p = Pair::new();
    assert!(wing_photovault_db::repo::CatalogStore::open(&p.dst).is_err());
    let old = fs::read(&p.src).unwrap();
    let new = fs::read(&p.dst).unwrap();
    p.run("prepare", true);
    p.phase("Prepared");
    p.run("prepare", false);
    p.run("switch", true);
    p.phase("ReadOnly");
    p.run("switch", false);
    p.run("resume", false);
    p.run("check", true);
    p.phase("Checked");
    assert_eq!(fs::read(&p.dst).unwrap(), new);
    p.run("resume", true);
    p.phase("Writable");
    let product = wing_photovault_db::repo::CatalogStore::open(&p.dst).unwrap();
    drop(product);
    let db = Connection::open(&p.dst).unwrap();
    db.execute(
        "INSERT INTO assets(public_id,created_at,updated_at) VALUES('after',1,1)",
        [],
    )
    .unwrap();
    assert_eq!(db.last_insert_rowid(), 501);
    drop(db);
    let changed = fs::read(&p.dst).unwrap();
    assert!(p.run("rollback", false).contains("preserve both"));
    assert_eq!(fs::read(&p.dst).unwrap(), changed);
    assert_eq!(fs::read(&p.src).unwrap(), old);
}

#[test]
fn rollback_requires_both_unchanged() {
    for changed in ["none", "src", "dst", "wal"] {
        let p = Pair::new();
        p.run("prepare", true);
        p.run("switch", true);
        match changed {
            "src" | "dst" => {
                Connection::open(if changed == "src" { &p.src } else { &p.dst })
                    .unwrap()
                    .execute("UPDATE assets SET rating=0 WHERE id=100", [])
                    .unwrap();
            }
            "wal" => fs::write(p.dst.with_extension("db-wal"), "incomplete").unwrap(),
            _ => (),
        }
        let before = [fs::read(&p.src).unwrap(), fs::read(&p.dst).unwrap()];
        p.run("rollback", changed == "none");
        p.phase(if changed == "none" {
            "RolledBack"
        } else {
            "ReadOnly"
        });
        assert_eq!(
            before,
            [fs::read(&p.src).unwrap(), fs::read(&p.dst).unwrap()]
        );
    }
}

#[test]
fn pre_switch_rejects_change_swap_unfinished_and_lock_contention() {
    for case in ["update", "swap", "unfinished", "busy", "partial"] {
        let p = Pair::new();
        p.run("prepare", true);
        let selector = p.src.with_extension("db.cutover");
        let mut held = None;
        match case {
            "update" => {
                Connection::open(&p.src)
                    .unwrap()
                    .execute("UPDATE assets SET rating=1 WHERE id=100", [])
                    .unwrap();
            }
            "swap" => {
                let original = p.dst.with_extension("original");
                fs::rename(&p.dst, &original).unwrap();
                fs::copy(original, &p.dst).unwrap();
            }
            "unfinished" => {
                Connection::open(&p.src).unwrap().execute("INSERT INTO operation_journal(id,op_group_id,op_type,state,created_at,updated_at) VALUES(900,'x','move','planned','2025-01-01T00:00:00+00:00','2025-01-01T00:00:00+00:00')",[]).unwrap();
            }
            "busy" => {
                let db = Connection::open(&selector).unwrap();
                db.execute_batch("BEGIN IMMEDIATE").unwrap();
                held = Some(db);
            }
            _ => fs::write(&selector, "partial").unwrap(),
        }
        let before = [
            fs::read(&p.src).unwrap(),
            fs::read(&p.dst).unwrap(),
            fs::read(&selector).unwrap(),
        ];
        p.run("switch", false);
        drop(held);
        assert_eq!(
            before,
            [
                fs::read(&p.src).unwrap(),
                fs::read(&p.dst).unwrap(),
                fs::read(&selector).unwrap()
            ]
        );
        if case != "partial" {
            p.phase("Prepared");
        }
    }
}

#[test]
fn full_comparison_detects_single_value_changes() {
    let p = Pair::new();
    let original = fs::read(&p.dst).unwrap();
    for (table,set) in [
        ("assets","rating=0 WHERE id=100"),
        ("assets","pick_status='unreviewed' WHERE id=100"),
        ("assets","hot_pinned=0 WHERE id=100"),
        ("assets","is_favorite=0 WHERE id=100"),
        ("assets","public_id='replaced' WHERE id=100"),
        ("asset_contents","asset_id=103 WHERE content_id=10"),
        ("chosen","content_id=11 WHERE asset_id=100"),
        ("metadata_overrides","origin='user' WHERE (asset_id,field,origin)=(SELECT asset_id,field,origin FROM metadata_overrides LIMIT 1)"),
        ("metadata_overrides","value_json='12345' WHERE (asset_id,field,origin)=(SELECT asset_id,field,origin FROM metadata_overrides LIMIT 1)"),
        ("files","rel_path='changed' WHERE id=30"),
        ("storage_mounts","root_path='changed' WHERE (storage_key,host_id)=(SELECT storage_key,host_id FROM storage_mounts LIMIT 1)"),
        ("legacy_location","root_path='changed' WHERE storage_key=1"),
        ("retained","observation='missing' WHERE event_id=1"),
        ("retention_history","reason='changed' WHERE kind='quarantine'"),
        ("retention_history","reason='changed' WHERE kind='trash'"),
        ("journal_history","error_message='changed' WHERE id=(SELECT min(id) FROM journal_history)"),
        ("catalog_meta","value='79' WHERE key='retention_seq.quarantine'"),
        ("sqlite_sequence","seq=499 WHERE name='assets'"),
    ] {
        fs::write(&p.dst,&original).unwrap();
        let db=Connection::open(&p.dst).unwrap();
        db.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,false).unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        assert_eq!(db.execute(&format!("UPDATE {table} SET {set}"),[]).unwrap(),1,"{table}");
        drop(db);
        eprintln!("{table}: {set}");
        let msg=p.run("prepare",false);
        assert!(msg.contains(table)||msg.contains("foreign key"),"{table}: {msg}");
        assert!(!p.src.with_extension("db.cutover").exists());
    }
}

#[test]
fn approved_merge_preserves_old_ids_and_sequence() {
    let mut p = Pair::new();
    p.dst = p.src.with_extension("merged.db");
    let out = Command::new(env!("CARGO_BIN_EXE_wingpv-migrate"))
        .arg(&p.src)
        .arg(&p.dst)
        .args(["--merge", "103:100"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let db = wing_photovault_db::repo::CatalogStore::open_snapshot_read_only(&p.dst).unwrap();
    assert_eq!(
        db.resolve_asset_by_public_id("pub-asset-103")
            .unwrap()
            .unwrap()
            .asset
            .id,
        100
    );
    drop(db);
    p.run("prepare", false);
    let out = p
        .command("prepare")
        .args(["--merge", "103:100"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    p.run("switch", true);
    p.phase("ReadOnly");
}

#[test]
fn independent_writer() {
    if let Some(path) = std::env::var_os("WINGPV_TEST_WRITER_DB") {
        let c = Connection::open(PathBuf::from(path)).unwrap();
        assert_eq!(
            c.execute("UPDATE assets SET rating=2 WHERE id=100", [])
                .unwrap(),
            1
        );
    }
}

#[test]
fn fresh_retry_after_external_write() {
    let mut p = Pair::new();
    p.run("prepare", true);
    let prior = fs::read(&p.dst).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "independent_writer"])
        .env("WINGPV_TEST_WRITER_DB", &p.src)
        .output()
        .unwrap();
    assert!(child.status.success());
    p.run("switch", false);
    p.phase("Prepared");
    assert!(!p.command("retry").arg(&p.dst).status().unwrap().success());
    let old = p.dst.clone();
    p.dst = p.src.with_extension("fresh.db");
    migrate_v10_to_v11(
        &MigrationOptions::new(&p.src, &p.dst),
        &mut MigrationHooks::default(),
    )
    .unwrap();
    let out = p.command("retry").arg(&p.dst).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    p.run("switch", true);
    p.run("check", true);
    p.run("rollback", true);
    p.phase("RolledBack");
    assert_eq!(fs::read(&old).unwrap(), prior);
    assert!(wing_photovault_db::repo::CatalogStore::open(&old).is_err());
    assert!(wing_photovault_db::repo::CatalogStore::open(&p.dst).is_err());
}

#[test]
fn reject_active_writer_and_unverifiable_gate() {
    let p = Pair::new();
    p.run("prepare", true);
    let writer = Connection::open(&p.src).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    p.run("switch", false);
    drop(writer);
    p.phase("Prepared");
    p.run("switch", true);
    fs::write(p.dst.with_extension("db.cutover-gate"), "incomplete").unwrap();
    p.run("rollback", false);
    p.run("check", false);
    p.phase("ReadOnly");
    assert!(wing_photovault_db::repo::CatalogStore::open(&p.dst).is_err());
}
