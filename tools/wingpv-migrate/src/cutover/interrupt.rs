use super::*;
use std::process::Command;
use wing_photovault_db::repo::CatalogStore;
use wing_photovault_migrate::{fixtures::*, migrate_v10_to_v11, MigrationHooks, MigrationOptions};

#[test]
fn child() {
    let Some(root) = std::env::var_os("WINGPV_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let action = Action::from_str(&std::env::var("WINGPV_TEST_ACTION").unwrap(), true).unwrap();
    run(Cli {
        action,
        src: root.join("old.db"),
        dst: (action == Action::Prepare).then(|| root.join("new.db")),
        merge: vec![],
    })
    .unwrap();
}

#[test]
fn crash_boundaries() {
    for interrupted_prepare in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("old.db");
        let dst = dir.path().join("new.db");
        let c = create_empty_canonical_v10(&src).unwrap();
        populate_boundary_v10(&c).unwrap();
        drop(c);
        migrate_v10_to_v11(
            &MigrationOptions::new(&src, &dst),
            &mut MigrationHooks::default(),
        )
        .unwrap();
        let before = [fs::read(&src).unwrap(), fs::read(&dst).unwrap()];
        let stop = |action: &str, point: &str| {
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "interrupt::child"])
                .env("WINGPV_TEST_ROOT", dir.path())
                .env("WINGPV_TEST_ACTION", action)
                .env("WINGPV_TEST_INTERRUPT", point)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(77), "{action} {point}: {out:?}");
            assert_eq!(before, [fs::read(&src).unwrap(), fs::read(&dst).unwrap()]);
        };
        let selector = sidecar_path(&src, ".cutover");
        if interrupted_prepare {
            stop("prepare", "before-install");
            assert!(!selector.exists());
            assert!(CatalogStore::open(&dst).is_err());
            continue;
        }
        for (action, point, expected) in [
            ("prepare", "after-install", Phase::Prepared),
            ("switch", "before-commit", Phase::Prepared),
            ("switch", "after-commit", Phase::ReadOnly),
            ("check", "reading", Phase::ReadOnly),
            ("check", "before-commit", Phase::ReadOnly),
            ("check", "after-commit", Phase::Checked),
            ("resume", "before-commit", Phase::Checked),
            ("resume", "after-commit", Phase::Writable),
        ] {
            stop(action, point);
            let db =
                Connection::open_with_flags(&selector, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
            let record = Record::read(&db, &src.canonicalize().unwrap()).unwrap();
            assert_eq!(record.phase, expected);
            assert_eq!(
                record.active(),
                if expected == Phase::Prepared {
                    &src
                } else {
                    &dst
                }
                .canonicalize()
                .unwrap()
            );
            assert_eq!(CatalogStore::open(&dst).is_ok(), expected == Phase::Writable);
        }
    }
}
