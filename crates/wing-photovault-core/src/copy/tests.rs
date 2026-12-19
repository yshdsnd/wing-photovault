use super::*;
use tempfile::tempdir;

#[test]
fn dry_run_never_creates_dirs_or_files() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src.cr3");
    fs::write(&src, b"raw-photo-bytes").unwrap();
    let dst = tmp.path().join("nested").join("dir").join("src.cr3");

    let res = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, None, true);
    assert_eq!(res.status, CopyStatus::WouldCopy);
    assert!(!dst.exists());
    assert!(!tmp.path().join("nested").exists());
}

#[test]
fn verified_copy_succeeds_skips_identical_and_refuses_differing_overwrite() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("IMG_0001.CR3");
    fs::write(&src, b"canon-cr3-original").unwrap();
    let expected = hash_file(&src, HashAlgorithm::Blake3, false)
        .unwrap()
        .hash_hex;
    let dst = tmp.path().join("out").join("2026").join("IMG_0001.CR3");

    // 1. Fresh copy succeeds and verifies
    let r1 = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, Some(&expected), false);
    assert_eq!(r1.status, CopyStatus::Copied);
    assert_eq!(fs::read(&dst).unwrap(), b"canon-cr3-original");

    // 2. Re-running with identical content skips safely
    let r2 = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, Some(&expected), false);
    assert_eq!(r2.status, CopyStatus::SkippedIdentical);

    // 3. Differing content at destination is NEVER overwritten
    fs::write(&dst, b"different-existing-file").unwrap();
    let r3 = verified_copy_file(&src, &dst, HashAlgorithm::Blake3, Some(&expected), false);
    assert_eq!(r3.status, CopyStatus::ConflictDifferentContent);
    assert_eq!(fs::read(&dst).unwrap(), b"different-existing-file");
}

#[test]
fn existing_destination_detects_same_size_edited_source_even_with_stale_expected_hash() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("src").join("a.jpg");
    let dst = tmp.path().join("dst").join("a.jpg");
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    fs::create_dir_all(dst.parent().unwrap()).unwrap();

    // Both start with the same 8-byte content; catalog records its hash.
    fs::write(&src, b"original").unwrap();
    fs::write(&dst, b"original").unwrap();
    let stale_catalog_hash = hash_file(&dst, HashAlgorithm::Blake3, false)
        .unwrap()
        .hash_hex;

    // Externally edit source to a different 8-byte content without rescanning.
    fs::write(&src, b"EDITED!!").unwrap();

    let res = verified_copy_file(
        &src,
        &dst,
        HashAlgorithm::Blake3,
        Some(&stale_catalog_hash),
        false,
    );
    assert_eq!(res.status, CopyStatus::ConflictDifferentContent);
    assert_eq!(fs::read(&src).unwrap(), b"EDITED!!");
    assert_eq!(fs::read(&dst).unwrap(), b"original");

    // When BOTH src and dst are edited to the same new content, but expected_hash_hex is
    // still the stale catalog hash, MUST NOT return SkippedIdentical (Fail Closed).
    fs::write(&dst, b"EDITED!!").unwrap();
    let res_both_stale = verified_copy_file(
        &src,
        &dst,
        HashAlgorithm::Blake3,
        Some(&stale_catalog_hash),
        false,
    );
    assert_eq!(res_both_stale.status, CopyStatus::Failed);

    // When src, dst, and expected_hash_hex all match, normal SkippedIdentical still works.
    let edited_hash = hash_file(&src, HashAlgorithm::Blake3, false)
        .unwrap()
        .hash_hex;
    let res_all_match = verified_copy_file(
        &src,
        &dst,
        HashAlgorithm::Blake3,
        Some(&edited_hash),
        false,
    );
    assert_eq!(res_all_match.status, CopyStatus::SkippedIdentical);
}

#[test]
fn rejects_path_traversal_and_hash_mismatch() {
    let tmp = tempdir().unwrap();
    assert!(safe_join_rel_path(tmp.path(), "../escape.jpg", false).is_err());
    assert!(safe_join_rel_path(tmp.path(), "C:/evil/a.jpg", false).is_err());
    assert_eq!(
        safe_join_rel_path(tmp.path(), "2026/2026_11_22/IMG_1.CR3", false).unwrap(),
        tmp.path().join("2026").join("2026_11_22").join("IMG_1.CR3")
    );
    assert_eq!(
        safe_join_rel_path(tmp.path(), "2026/2026_11_22/IMG_1.CR3", true).unwrap(),
        tmp.path().join("IMG_1.CR3")
    );

    let src = tmp.path().join("corrupt.cr3");
    fs::write(&src, b"tampered-bytes").unwrap();
    let dst = tmp.path().join("out").join("corrupt.cr3");
    let r = verified_copy_file(
        &src,
        &dst,
        HashAlgorithm::Blake3,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
        false,
    );
    assert_eq!(r.status, CopyStatus::Failed);
    assert!(!dst.exists());
}

#[test]
fn parses_only_exact_wingpv_copy_tmp_filenames() {
    assert_eq!(
        parse_wingpv_copy_tmp_filename(".wingpv-copy-12345-0.tmp"),
        Some((12345, 0))
    );
    assert_eq!(
        parse_wingpv_copy_tmp_filename(".wingpv-copy-999-42.tmp"),
        Some((999, 42))
    );
    assert_eq!(parse_wingpv_copy_tmp_filename("IMG_0001.CR3"), None);
    assert_eq!(parse_wingpv_copy_tmp_filename(".wingpv-copy-12345.tmp"), None);
    assert_eq!(parse_wingpv_copy_tmp_filename(".wingpv-copy-abc-1.tmp"), None);
    assert_eq!(parse_wingpv_copy_tmp_filename(".wingpv-copy-1-2-3.tmp"), None);
    assert_eq!(parse_wingpv_copy_tmp_filename("wingpv-copy-1-2.tmp"), None);
}

#[test]
fn formats_and_parses_unique_work_copy_names() {
    assert_eq!(
        format_unique_work_copy_name(Some(12345), 99, "IMG_0001.CR3"),
        "WPV_12345_IMG_0001.CR3"
    );
    assert_eq!(
        format_unique_work_copy_name(Some(12345), 100, "IMG_0001.CR3.xmp"),
        "WPV_12345_IMG_0001.CR3.xmp"
    );
    // Idempotent: does not double-prefix
    assert_eq!(
        format_unique_work_copy_name(Some(12345), 99, "WPV_12345_IMG_0001.CR3"),
        "WPV_12345_IMG_0001.CR3"
    );
    assert_eq!(
        apply_unique_work_copy_rel_path("2026/2026_10_01/IMG_0001.CR3", Some(42), 7),
        "2026/2026_10_01/WPV_42_IMG_0001.CR3"
    );
    assert_eq!(parse_wpv_asset_id_from_name("WPV_12345_IMG_0001"), Some(12345));
    assert_eq!(
        parse_wpv_asset_id_from_name("wpv_12345_IMG_0001-Edit.jpg"),
        Some(12345)
    );
    assert_eq!(parse_wpv_asset_id_from_name("WPV_999.jpg"), Some(999));
    assert_eq!(parse_wpv_asset_id_from_name("WPV_0_IMG.jpg"), None);
    assert_eq!(parse_wpv_asset_id_from_name("IMG_0001.JPG"), None);
    // Custom prefix sanitization and formatting
    assert_eq!(sanitize_work_copy_prefix("AIRSHOW_").unwrap(), "AIRSHOW");
    assert!(sanitize_work_copy_prefix("../bad").is_err());
    assert_eq!(
        format_unique_work_copy_name_with_prefix(Some(42), 7, "IMG_0001.CR3", "AIRSHOW_"),
        "AIRSHOW_42_IMG_0001.CR3"
    );
}
