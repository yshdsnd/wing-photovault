use super::*;
use std::fs;

#[test]
fn emits_valid_jsonl_manifest_without_db() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("2026");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("IMG_0001.JPG"), b"dummy jpeg bytes").unwrap();
    fs::write(sub.join("IMG_0001.xmp"), b"<xmp/>").unwrap();
    fs::write(sub.join("._IMG_0001.JPG"), b"appledouble").unwrap();

    let opts = EmitManifestOptions {
        storage_id: "nas_backup_saturn".into(),
        root: tmp.path().to_path_buf(),
        hash_algo: HashAlgorithm::Blake3,
        partial_hash: true,
        native_exif: false,
        follow_symlinks: false,
        exclude_paths: vec![],
        cooldown_every: 0,
        cooldown_secs: 0,
        max_files: None,
        allowed_exts: None,
        state_cache: None,
        changed_since_ns: None,
        wait_cache_ack: false,
    };

    let mut buf: Vec<u8> = Vec::new();
    let summary = emit_manifest_jsonl(&opts, &mut buf, |_| {}).unwrap();
    assert_eq!(summary.files_emitted, 2);
    assert_eq!(summary.errors, 0);

    let text = String::from_utf8(buf).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    for line in lines {
        let rec: ScanManifestRecord = serde_json::from_str(line).unwrap();
        assert_eq!(rec.storage_id, "nas_backup_saturn");
        assert!(rec.validate().is_ok());
    }
}

#[test]
fn state_cache_and_changed_since_enable_incremental_emission() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("2026");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("IMG_0001.JPG"), b"photo-one").unwrap();
    fs::write(sub.join("IMG_0002.JPG"), b"photo-two").unwrap();
    let cache_path = tmp.path().join("state.tsv");

    let opts = EmitManifestOptions {
        storage_id: "nas_backup_saturn".into(),
        root: sub.clone(),
        hash_algo: HashAlgorithm::Blake3,
        partial_hash: true,
        native_exif: false,
        follow_symlinks: false,
        exclude_paths: vec![],
        cooldown_every: 0,
        cooldown_secs: 0,
        max_files: None,
        allowed_exts: None,
        state_cache: Some(cache_path.clone()),
        changed_since_ns: None,
        wait_cache_ack: false,
    };

    // Run 1: emits both files and persists TSV state cache
    let mut buf1 = Vec::new();
    let s1 = emit_manifest_jsonl(&opts, &mut buf1, |_| {}).unwrap();
    assert_eq!(s1.files_emitted, 2);
    assert_eq!(s1.files_skipped_unchanged, 0);
    assert!(cache_path.exists());

    // Run 2: skips both unchanged files (0 bytes hashed)
    let mut buf2 = Vec::new();
    let s2 = emit_manifest_jsonl(&opts, &mut buf2, |_| {}).unwrap();
    assert_eq!(s2.files_emitted, 0);
    assert_eq!(s2.files_skipped_unchanged, 2);
    assert_eq!(s2.bytes_hashed, 0);

    // Run 3: add 1 new file -> emits ONLY the new file
    fs::write(sub.join("IMG_0003.JPG"), b"photo-three").unwrap();
    let mut buf3 = Vec::new();
    let s3 = emit_manifest_jsonl(&opts, &mut buf3, |_| {}).unwrap();
    assert_eq!(s3.files_emitted, 1);
    assert_eq!(s3.files_skipped_unchanged, 2);

    // --changed-since parsing & future cutoff skips all files with O(1) RAM
    assert!(parse_changed_since_ns("24h").is_ok());
    assert!(parse_changed_since_ns("7d").is_ok());
    assert!(parse_changed_since_ns("2026-12-01").is_ok());
    assert!(parse_changed_since_ns("not-a-date").is_err());

    let mut opts_since = opts.clone();
    opts_since.state_cache = None;
    opts_since.changed_since_ns = Some(i64::MAX);
    let mut buf4 = Vec::new();
    let s4 = emit_manifest_jsonl(&opts_since, &mut buf4, |_| {}).unwrap();
    assert_eq!(s4.files_emitted, 0);
    assert_eq!(s4.files_skipped_unchanged, 3);
}

#[test]
fn changed_since_skip_does_not_poison_state_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("2026");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("IMG_0001.JPG"), b"photo-one").unwrap();
    fs::write(sub.join("IMG_0002.JPG"), b"photo-two").unwrap();
    let cache_path = tmp.path().join("state.tsv");

    // Run 1: combined --changed-since (future cutoff) + --state-cache skips both files
    let opts_combined = EmitManifestOptions {
        storage_id: "nas_backup_saturn".into(),
        root: sub.clone(),
        hash_algo: HashAlgorithm::Blake3,
        partial_hash: true,
        native_exif: false,
        follow_symlinks: false,
        exclude_paths: vec![],
        cooldown_every: 0,
        cooldown_secs: 0,
        max_files: None,
        allowed_exts: None,
        state_cache: Some(cache_path.clone()),
        changed_since_ns: Some(i64::MAX),
        wait_cache_ack: false,
    };
    let mut buf1 = Vec::new();
    let s1 = emit_manifest_jsonl(&opts_combined, &mut buf1, |_| {}).unwrap();
    assert_eq!(s1.files_emitted, 0);
    assert_eq!(s1.files_skipped_unchanged, 2);

    // Run 2: subsequent --state-cache run WITHOUT --changed-since must STILL emit both files
    let mut opts_cache_only = opts_combined;
    opts_cache_only.changed_since_ns = None;
    let mut buf2 = Vec::new();
    let s2 = emit_manifest_jsonl(&opts_cache_only, &mut buf2, |_| {}).unwrap();
    assert_eq!(s2.files_emitted, 2);
    assert_eq!(s2.files_skipped_unchanged, 0);
}

#[test]
fn parse_changed_since_ns_rejects_overflow_without_panic() {
    assert!(parse_changed_since_ns("1000000000d").is_err());
    assert!(parse_changed_since_ns("9223372036854775807d").is_err());
    assert!(parse_changed_since_ns("999999999999999999").is_err());
    assert!(parse_changed_since_ns("9999-12-31T23:59:59Z").is_err());
    assert!(parse_changed_since_ns("9999-12-31").is_err());
}
