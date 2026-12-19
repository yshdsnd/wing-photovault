use super::*;
use wing_photovault_core::hashing::hash_file;

#[test]
fn self_transfer_is_refused_fail_closed_for_both_move_and_restore() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("photo.jpg");
    std::fs::write(&file, b"image-bytes").unwrap();
    let hash = hash_file(&file, HashAlgorithm::Blake3, false).unwrap().hash_hex;

    // Direct self-path and aliased `sub/../photo.jpg` must both be refused
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    let aliased = dir.path().join("sub").join("..").join("photo.jpg");

    assert!(move_file_to_hidden_box(&file, &file, HashAlgorithm::Blake3, &hash, false).is_err());
    assert!(move_file_to_hidden_box(&file, &aliased, HashAlgorithm::Blake3, &hash, false).is_err());
    assert!(prepare_verified_copy_restore(&file, &aliased, HashAlgorithm::Blake3, &hash, false).is_err());
    assert!(prepare_verified_copy_restore(&file, &aliased, HashAlgorithm::Blake3, &hash, true).is_err());

    // Stage 2 must also refuse to delete source if dst resolves to src
    assert!(matches!(
        remove_box_source_after_commit(&file, &aliased),
        SourceRemoval::Retained(_)
    ));
    assert!(file.exists(), "source file must never be deleted on self-target");
}

#[test]
fn existing_destination_policies_distinguish_identical_vs_different_content() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.jpg");
    let dst_same = dir.path().join("dst_same.jpg");
    let dst_diff = dir.path().join("dst_diff.jpg");
    std::fs::write(&src, b"identical-content").unwrap();
    std::fs::write(&dst_same, b"identical-content").unwrap();
    std::fs::write(&dst_diff, b"different-content").unwrap();
    let hash = hash_file(&src, HashAlgorithm::Blake3, false).unwrap().hash_hex;

    // RefuseExisting rejects even identical content
    assert!(
        move_file_to_hidden_box(&src, &dst_same, HashAlgorithm::Blake3, &hash, false).is_err()
    );
    assert!(
        move_file_to_hidden_box(&src, &dst_diff, HashAlgorithm::Blake3, &hash, false).is_err()
    );

    // Copy-first restore rejects different content, reuses identical distinct file
    assert!(
        prepare_verified_copy_restore(&src, &dst_diff, HashAlgorithm::Blake3, &hash, false)
            .is_err()
    );
    assert_eq!(
        prepare_verified_copy_restore(&src, &dst_same, HashAlgorithm::Blake3, &hash, false)
            .unwrap(),
        TransferMethod::ReusedIdenticalDest
    );
    // Source is still intact until caller commits DB and invokes stage 2
    assert!(src.exists());
    assert_eq!(
        remove_box_source_after_commit(&src, &dst_same),
        SourceRemoval::Removed
    );
    assert!(!src.exists());
    assert!(dst_same.exists());
}

#[test]
fn dry_run_purity_same_volume_rename_and_retained_source_reporting() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("orig.jpg");
    let dst = dir.path().join("box").join("orig.jpg");
    std::fs::write(&src, b"payload-123").unwrap();
    let hash = hash_file(&src, HashAlgorithm::Blake3, false).unwrap().hash_hex;

    // Dry-run does not create dst or delete src
    let dry = move_file_to_hidden_box(&src, &dst, HashAlgorithm::Blake3, &hash, true).unwrap();
    assert_eq!(dry.method, TransferMethod::DryRunPreview);
    assert_eq!(dry.source_removal, SourceRemoval::NotAttemptedDryRun);
    assert!(src.exists());
    assert!(!dst.exists());

    // Real move on same volume uses atomic rename
    let moved = move_file_to_hidden_box(&src, &dst, HashAlgorithm::Blake3, &hash, false).unwrap();
    assert_eq!(moved.method, TransferMethod::Renamed);
    assert_eq!(moved.source_removal, SourceRemoval::MovedByRename);
    assert!(!src.exists());
    assert!(dst.exists());

    // Copy-first restore + simulated source removal failure (missing src or non-existent dst)
    let restored = dir.path().join("restored.jpg");
    let method =
        prepare_verified_copy_restore(&dst, &restored, HashAlgorithm::Blake3, &hash, false)
            .unwrap();
    assert_eq!(method, TransferMethod::VerifiedCopy);
    assert!(dst.exists(), "source remains intact if DB commit fails");
    assert!(restored.exists());

    // If dst disappears before stage 2, source removal refuses and returns Retained
    let missing_dst = dir.path().join("missing_dst.jpg");
    assert!(matches!(
        remove_box_source_after_commit(&dst, &missing_dst),
        SourceRemoval::Retained(_)
    ));
    assert!(dst.exists());
}
