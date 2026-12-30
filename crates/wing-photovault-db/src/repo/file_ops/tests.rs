use std::fs;

use tempfile::tempdir;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{AccessMode, BackupMode, HashAlgorithm, MediaType, StorageTier};

use super::*;
use crate::repo::storage::{IdentityRequirement, StoragePolicy};

#[test]
fn stream_copy_and_exclusive_publish_preserve_existing_and_foreign_files() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.jpg");
    fs::write(&src, b"original-payload").unwrap();

    // 1. Existing file at tmp_path is refused without overwriting (`created == false`)
    let existing_tmp = dir.path().join(".wingpv-tmp-1-existing");
    fs::write(&existing_tmp, b"keep-me").unwrap();
    let out_existing = stream_copy_to_tmp(&src, &existing_tmp, false);
    assert!(!out_existing.created);
    assert!(out_existing.result.is_err());
    assert_eq!(fs::read(&existing_tmp).unwrap(), b"keep-me");

    // 2. Missing OS identity aborts before writing payload (`created == true, identity == None`)
    let no_id_tmp = dir.path().join(".wingpv-tmp-2-noid");
    let out_noid = stream_copy_to_tmp(&src, &no_id_tmp, true);
    assert!(out_noid.created);
    assert!(out_noid.identity.is_none());
    assert!(out_noid.result.is_err());
    assert_eq!(fs::read(&no_id_tmp).unwrap(), b"");

    // 3. Normal stream copy + exclusive publish succeeds and removes tmp
    let tmp1 = dir.path().join(make_owned_tmp_name(3));
    let out1 = stream_copy_to_tmp(&src, &tmp1, false);
    assert!(out1.created);
    assert!(out1.identity.is_some());
    out1.result.unwrap();
    let dst1 = dir.path().join("published.jpg");
    let owned1 = OwnedTmpFile {
        path: tmp1.clone(),
        rel_path: tmp1.file_name().unwrap().to_string_lossy().into_owned(),
        identity: out1.identity,
    };
    assert_eq!(
        publish_tmp_exclusively(&owned1, &dst1).unwrap(),
        PublishOutcome::Published
    );
    assert_eq!(fs::read(&dst1).unwrap(), b"original-payload");
    assert!(!tmp1.exists());

    // 4. Existing destination is NEVER overwritten; owned tmp is cleaned up
    let tmp2 = dir.path().join(make_owned_tmp_name(4));
    let out2 = stream_copy_to_tmp(&src, &tmp2, false);
    out2.result.unwrap();
    let dst2 = dir.path().join("already_there.jpg");
    fs::write(&dst2, b"different-existing").unwrap();
    let owned2 = OwnedTmpFile {
        path: tmp2.clone(),
        rel_path: tmp2.file_name().unwrap().to_string_lossy().into_owned(),
        identity: out2.identity,
    };
    assert_eq!(
        publish_tmp_exclusively(&owned2, &dst2).unwrap(),
        PublishOutcome::AlreadyExists
    );
    assert_eq!(fs::read(&dst2).unwrap(), b"different-existing");
    assert!(!tmp2.exists());

    // 5. Swapped/foreign tmp file (different FileIdentity) is refused and preserved
    let tmp3 = dir.path().join(make_owned_tmp_name(5));
    let out3 = stream_copy_to_tmp(&src, &tmp3, false);
    out3.result.unwrap();
    let owned3 = OwnedTmpFile {
        path: tmp3.clone(),
        rel_path: tmp3.file_name().unwrap().to_string_lossy().into_owned(),
        identity: out3.identity,
    };
    // Create the foreign file while `tmp3` still holds its inode so Linux ext4/tmpfs
    // cannot immediately recycle the freed `(dev, ino)` into the replacement file.
    let foreign3 = dir.path().join("foreign-replacement-3.tmp");
    fs::write(&foreign3, b"foreign-file").unwrap();
    fs::rename(&foreign3, &tmp3).unwrap();
    let dst3 = dir.path().join("never_published.jpg");
    assert!(publish_tmp_exclusively(&owned3, &dst3).is_err());
    assert!(!dst3.exists());
    assert_eq!(fs::read(&tmp3).unwrap(), b"foreign-file");
}

#[test]
fn safe_cleanup_owned_tmp_verifies_mount_and_identity() {
    let dir = tempdir().unwrap();
    let root_a = dir.path().join("root_a");
    let root_b = dir.path().join("root_b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let cfg = StorageConfig {
        id: "hot_1".into(),
        root: root_a.clone(),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("dom".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
    };
    db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount("hot_1", "h1", &root_a).unwrap();

    let expected = ExpectedMount {
        storage_id: "hot_1".into(),
        root_path: root_a.clone(),
        expected_volume_id: None,
    };

    let src = dir.path().join("src.jpg");
    fs::write(&src, b"payload").unwrap();

    // Owned tmp is removed cleanly when mount and identity match
    let tmp_name = make_owned_tmp_name(10);
    let tmp_rel = make_tmp_rel_path("2026/a.jpg", &tmp_name);
    fs::create_dir_all(root_a.join("2026")).unwrap();
    let tmp_path = root_a.join(&tmp_rel);
    let out = stream_copy_to_tmp(&src, &tmp_path, false);
    out.result.unwrap();
    let owned = OwnedTmpFile {
        path: tmp_path.clone(),
        rel_path: tmp_rel.clone(),
        identity: out.identity,
    };
    // Allocate the foreign file before removing `tmp_path` so Linux ext4/tmpfs
    // cannot immediately reuse the freed `(dev, ino)` at `tmp_path`.
    let foreign_tmp = root_a.join("2026").join("foreign-replacement.tmp");
    fs::write(&foreign_tmp, b"foreign").unwrap();
    assert_eq!(
        db.safe_cleanup_owned_tmp(
            &expected,
            "h1",
            StoragePolicy::ManagedWrite,
            IdentityRequirement::AllowUnregistered,
            false,
            &owned,
        ),
        None
    );
    assert!(!tmp_path.exists());

    // Foreign file at same path is preserved and reported
    fs::rename(&foreign_tmp, &tmp_path).unwrap();
    let note = db
        .safe_cleanup_owned_tmp(
            &expected,
            "h1",
            StoragePolicy::ManagedWrite,
            IdentityRequirement::AllowUnregistered,
            false,
            &owned,
        )
        .unwrap();
    assert!(note.contains("file identity unverified"));
    assert_eq!(fs::read(&tmp_path).unwrap(), b"foreign");

    // Mount root change prevents cleanup and preserves file
    db.upsert_storage_mount("hot_1", "h1", &root_b).unwrap();
    let note_mount = db
        .safe_cleanup_owned_tmp(
            &expected,
            "h1",
            StoragePolicy::ManagedWrite,
            IdentityRequirement::AllowUnregistered,
            false,
            &owned,
        )
        .unwrap();
    assert!(note_mount.contains("mount/volume changed"));
    assert_eq!(fs::read(&tmp_path).unwrap(), b"foreign");

    // Utility checks: hash algo default & free space guard
    assert_eq!(parse_hash_algo("sha256"), HashAlgorithm::Sha256);
    assert_eq!(parse_hash_algo("blake3"), HashAlgorithm::Blake3);
    assert_eq!(parse_hash_algo("unknown"), HashAlgorithm::Blake3);
    assert!(check_free_space(&root_a, "hot_1", 100, 50, Some(150)).is_ok());
    assert!(check_free_space(&root_a, "hot_1", 100, 50, Some(149)).is_err());
}
