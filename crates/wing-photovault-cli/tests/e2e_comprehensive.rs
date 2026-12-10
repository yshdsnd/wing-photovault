mod common;

use common::TestVault;
use std::fs;

#[test]
fn e2e_conflict_resolve_quarantine_trash_clean_and_incremental_scan() {
    let vault = TestVault::new("conflict_lifecycle");

    let healthy_bytes = b"healthy-raw-payload-for-conflict-lifecycle-test-0001";
    let corrupted_bytes = b"CORRUPT-raw-payload-for-conflict-lifecycle-test-XXXX";

    vault.write_file("hdd_archive", "2020/2020_03_15/IMG_1001.CR2", healthy_bytes);
    vault.write_file("hdd_archive", "2020/2020_03_15/IMG_1002.CR2", b"other-healthy-raw-0002");

    // 1. Initial scan + backup + verify
    vault.run_ok_text(&["scan"]);
    vault.assert_all_storages_match_db();

    vault.assert_dry_run_pure(&["backup", "-n"]);
    vault.run_ok_text(&["backup", "--yes"]);
    vault.assert_all_storages_match_db();

    let verify_ok = vault.run_json(&["verify", "hdd_archive"]);
    assert_eq!(verify_ok[0]["corrupted"], 0, "unexpected verify JSON: {verify_ok}");
    assert_eq!(verify_ok[0]["missing"], 0, "unexpected verify JSON: {verify_ok}");

    // 2. Inject bit-rot / corruption on hdd_archive (same byte length, different content)
    vault.write_file("hdd_archive", "2020/2020_03_15/IMG_1001.CR2", corrupted_bytes);

    // Full scan registers the new hash, creating a same-rel_path conflict vs nas_backup
    vault.run_ok_text(&["scan", "hdd_archive", "--full"]);

    let conflicts = vault.run_json(&["conflict", "--diagnose"]);
    assert_eq!(conflicts["total_conflicts"], 1, "expected exactly 1 conflict: {conflicts}");

    // 3. Resolve conflict using backup:
    //    - Without --allow-larger-src, same-size src is skipped (Fail-Closed invariant).
    //    - With --allow-larger-src, dry-run is pure and apply replaces with backup bytes.
    vault.assert_dry_run_pure(&[
        "conflict",
        "hdd_archive",
        "--resolve",
        "use-backup",
        "--backup",
        "nas_backup",
        "--allow-larger-src",
        "-n",
    ]);
    vault.run_ok_text(&[
        "conflict",
        "hdd_archive",
        "--resolve",
        "use-backup",
        "--backup",
        "nas_backup",
        "--allow-larger-src",
        "--yes",
    ]);

    // Healthy bytes must now be restored on disk
    let restored = fs::read(vault.hdd_archive.join("2020/2020_03_15/IMG_1001.CR2")).unwrap();
    assert_eq!(restored, healthy_bytes);
    vault.assert_all_storages_match_db();

    // Quarantine list should contain 1 replaced conflict file with canonical path format
    let q_text = vault.run_ok_text(&["quarantine"]);
    assert!(q_text.contains("hdd_archive:/2020/2020_03_15/IMG_1001.CR2"), "unexpected quarantine output:\n{q_text}");

    let q_json = vault.run_json(&["quarantine"]);
    let q_arr = q_json.as_array().expect("quarantine JSON should be array");
    assert_eq!(q_arr.len(), 1);
    let q_id = q_arr[0]["id"].as_i64().unwrap().to_string();

    // 4. Move quarantined conflict remnant to trash: must NOT require --allow-last-copy
    vault.assert_dry_run_pure(&["quarantine", "--trash", &q_id, "-n"]);
    vault.run_ok_text(&["quarantine", "--trash", &q_id, "--yes"]);

    let t_text = vault.run_ok_text(&["trash"]);
    assert!(t_text.contains("hdd_archive:/2020/2020_03_15/IMG_1001.CR2"), "unexpected trash output:\n{t_text}");

    // 5. Permanently clean trash (dry-run purity first)
    vault.assert_dry_run_pure(&["trash", "--clean", "-n"]);
    vault.run_ok_text(&["trash", "--clean", "--yes"]);

    // CRITICAL REGRESSION CHECK (commit 5a84d43):
    // Cleaning the replaced conflict remnant from trash must NOT delete the healthy DB row!
    vault.assert_all_storages_match_db();

    let find_rows = vault.run_json(&["find", "--path", "2020/2020_03_15/IMG_1001.CR2"]);
    let find_arr = find_rows.as_array().unwrap();
    assert_eq!(
        find_arr.len(),
        2,
        "expected both hdd_archive and nas_backup rows to remain present: {find_rows}"
    );

    // 6. Incremental scan must see 0 added, 0 missing, and verify must pass cleanly
    let inc = vault.run_json(&["scan", "hdd_archive"]);
    assert_eq!(inc[0]["files_added"], 0);
    assert_eq!(inc[0]["files_missing"], 0);

    let verify_after = vault.run_json(&["verify", "hdd_archive"]);
    assert_eq!(verify_after[0]["corrupted"], 0, "unexpected verify JSON: {verify_after}");
    assert_eq!(verify_after[0]["missing"], 0, "unexpected verify JSON: {verify_after}");

    // 7. Wildcard --path and regex --path-rx / --path-regex (plus Fail-Closed on invalid regex)
    let wc_rows = vault.run_json(&["find", "hdd_archive", "--path", "/2020/*_100?.cr2"]);
    assert_eq!(wc_rows.as_array().unwrap().len(), 2);
    let rx_rows = vault.run_json(&["find", "hdd_archive", "--path-rx", r"IMG_100[1]\.cr2$"]);
    assert_eq!(rx_rows.as_array().unwrap().len(), 1);
    let bad_rx = vault.run_err(&["find", "--path-rx", "[unclosed"]);
    assert!(
        bad_rx.to_ascii_lowercase().contains("invalid --path-regex"),
        "expected invalid regex error, got:\n{bad_rx}"
    );
}

#[test]
fn e2e_external_delete_missing_and_incremental_scan_recovery() {
    let vault = TestVault::new("external_delete_recovery");

    let payload = b"external-delete-and-recovery-test-payload";
    let path_on_disk = vault.write_file("ssd_hot", "2026/2026_12_06/IMG_9001.CR3", payload);
    vault.write_file("ssd_hot", "2026/2026_12_06/IMG_9002.CR3", b"second-file-payload");

    vault.run_ok_text(&["scan", "ssd_hot"]);
    vault.assert_disk_matches_db("ssd_hot");

    // Simulate external deletion by user/OS outside wingpv
    let backup_copy = vault.root_dir.join("external_tmp_IMG_9001.CR3");
    fs::rename(&path_on_disk, &backup_copy).unwrap();

    // Incremental scan should mark IMG_9001.CR3 as missing
    let scan_missing = vault.run_json(&["scan", "ssd_hot"]);
    assert_eq!(scan_missing[0]["files_missing"], 1);

    let missing_text = vault.run_ok_text(&["missing"]);
    assert!(
        missing_text.contains("ssd_hot:/2026/2026_12_06/IMG_9001.CR3"),
        "expected missing path in output:\n{missing_text}"
    );
    vault.assert_dry_run_pure(&["missing", "--prune", "-n"]);

    // Restore the exact same file (preserving original size & mtime!)
    fs::rename(&backup_copy, &path_on_disk).unwrap();

    // CRITICAL REGRESSION CHECK (commit 5a84d43):
    // Incremental scan (WITHOUT --full) must NOT skip the restored file!
    let scan_recovered = vault.run_json(&["scan", "ssd_hot"]);
    assert!(
        scan_recovered[0]["files_added"].as_u64().unwrap() >= 1
            || scan_recovered[0]["files_updated"].as_u64().unwrap() >= 1,
        "incremental scan failed to re-index recovered file: {scan_recovered}"
    );
    assert_eq!(scan_recovered[0]["files_missing"], 0);
    vault.assert_disk_matches_db("ssd_hot");

    // Subsequent incremental scan should skip both unchanged files
    let scan_idle = vault.run_json(&["scan", "ssd_hot"]);
    assert_eq!(scan_idle[0]["files_added"], 0);
    assert_eq!(scan_idle[0]["files_skipped"], 2);
}

#[test]
fn e2e_quarantine_and_trash_restore_roundtrip_and_last_copy_guard() {
    let vault = TestVault::new("restore_and_last_copy");

    // Duplicate payload across ssd_hot and ssd_warm
    let dup_payload = b"duplicate-photo-payload-across-tiers-001";
    vault.write_file("ssd_hot", "2026/2026_05_01/DUP_0001.JPG", dup_payload);
    vault.write_file("ssd_warm", "2026/2026_05_01/DUP_0001.JPG", dup_payload);

    // Unique last-copy file on ssd_hot (not backed up anywhere)
    vault.write_file("ssd_hot", "2026/2026_05_01/UNIQUE_0001.JPG", b"unique-last-copy-payload-001");

    vault.run_ok_text(&["scan"]);
    vault.assert_all_storages_match_db();

    // 1. Duplicate quarantine -> restore round-trip
    vault.assert_dry_run_pure(&["duplicates", "--quarantine", "-n"]);
    vault.run_ok_text(&["duplicates", "--quarantine"]);
    vault.assert_all_storages_match_db();

    let q_json = vault.run_json(&["quarantine"]);
    let q_arr = q_json.as_array().unwrap();
    assert_eq!(q_arr.len(), 1);
    let q_id = q_arr[0]["id"].as_i64().unwrap().to_string();

    vault.assert_dry_run_pure(&["quarantine", "--restore", &q_id, "-n"]);
    vault.run_ok_text(&["quarantine", "--restore", &q_id, "--yes"]);
    vault.assert_all_storages_match_db();

    // 2. Last-copy guard on trash --put
    let err = vault.run_err(&["trash", "--put", "ssd_hot:/2026/2026_05_01/UNIQUE_0001.JPG", "--yes"]);
    assert!(
        err.to_ascii_lowercase().contains("last-copy")
            || err.to_ascii_lowercase().contains("allow-last-copy"),
        "expected last-copy refusal error, got:\n{err}"
    );
    vault.assert_all_storages_match_db();

    // With --allow-last-copy, trash --put moves to trash
    vault.assert_dry_run_pure(&[
        "trash",
        "--put",
        "ssd_hot:/2026/2026_05_01/UNIQUE_0001.JPG",
        "--allow-last-copy",
        "-n",
    ]);
    vault.run_ok_text(&[
        "trash",
        "--put",
        "ssd_hot:/2026/2026_05_01/UNIQUE_0001.JPG",
        "--allow-last-copy",
        "--yes",
    ]);
    vault.assert_all_storages_match_db();

    // Restore from trash returns file to disk & DB
    let t_json = vault.run_json(&["trash"]);
    let t_items = t_json["items"].as_array().expect("trash JSON items array");
    assert_eq!(t_items.len(), 1);
    let t_id = t_items[0]["id"].as_i64().unwrap().to_string();

    vault.assert_dry_run_pure(&["trash", "--restore", &t_id, "-n"]);
    vault.run_ok_text(&["trash", "--restore", &t_id, "--yes"]);
    vault.assert_all_storages_match_db();
}

#[test]
fn e2e_tier_moves_backup_restore_and_read_only_guard() {
    let vault = TestVault::new("tier_moves_and_ro_guard");

    vault.write_file("ssd_hot", "2026/2026_12_06/HOT_0001.CR3", b"hot-tier-photo-0001");
    vault.write_file("ssd_warm", "2025/2025_05_04/WARM_0001.CR3", b"warm-tier-photo-0001");
    vault.write_file("nas_ext_ro", "2011/2011_09_17/RO_0001.CR2", b"external-readonly-backup-0001");

    vault.run_ok_text(&["scan"]);
    vault.assert_all_storages_match_db();

    // Backup managed storages to nas_backup
    vault.run_ok_text(&["backup", "--yes"]);
    vault.assert_all_storages_match_db();

    // 1. Read-only / external Fail-Closed guards
    let ro_del = vault.run_err(&["trash", "--put", "nas_ext_ro:/2011/2011_09_17/RO_0001.CR2", "--allow-last-copy", "--yes"]);
    assert!(
        ro_del.to_ascii_lowercase().contains("read_only")
            || ro_del.to_ascii_lowercase().contains("external")
            || ro_del.to_ascii_lowercase().contains("refus"),
        "expected read_only/external refusal on trash --put, got:\n{ro_del}"
    );
    let ro_bk = vault.run_err(&["backup", "--to", "nas_ext_ro", "--yes"]);
    assert!(
        ro_bk.to_ascii_lowercase().contains("read_only")
            || ro_bk.to_ascii_lowercase().contains("external")
            || ro_bk.to_ascii_lowercase().contains("backup"),
        "expected refusal writing backup to read_only/external storage, got:\n{ro_bk}"
    );
    assert!(vault.nas_ext_ro.join("2011/2011_09_17/RO_0001.CR2").exists());

    // 2. Tier summary & move HOT -> WARM -> ARCHIVE
    vault.run_ok_text(&["move", "-l"]);
    vault.assert_dry_run_pure(&["move", "ssd_hot:/2026/2026_12_06", "--to", "warm", "-n"]);
    vault.run_ok_text(&["move", "ssd_hot:/2026/2026_12_06", "--to", "warm", "--yes"]);
    vault.assert_all_storages_match_db();
    assert!(!vault.ssd_hot.join("2026/2026_12_06/HOT_0001.CR3").exists());
    assert!(vault.ssd_warm.join("2026/2026_12_06/HOT_0001.CR3").exists());

    // Demote 1 tier: WARM -> ARCHIVE
    vault.assert_dry_run_pure(&["move", "ssd_warm:/2026/2026_12_06", "--demote", "1", "-n"]);
    vault.run_ok_text(&["move", "ssd_warm:/2026/2026_12_06", "--demote", "1", "--yes"]);
    vault.assert_all_storages_match_db();
    assert!(vault.hdd_archive.join("2026/2026_12_06/HOT_0001.CR3").exists());

    // 3. Move backed-up copy on hdd_archive to trash, then restore from nas_backup via `backup --restore`
    vault.run_ok_text(&["trash", "--put", "hdd_archive:/2026/2026_12_06/HOT_0001.CR3", "--yes"]);
    vault.assert_all_storages_match_db();
    assert!(!vault.hdd_archive.join("2026/2026_12_06/HOT_0001.CR3").exists());

    vault.assert_dry_run_pure(&[
        "backup",
        "--restore",
        "nas_backup:/2026/2026_12_06/HOT_0001.CR3",
        "--to",
        "ssd_hot",
        "-n",
    ]);
    vault.run_ok_text(&[
        "backup",
        "--restore",
        "nas_backup:/2026/2026_12_06/HOT_0001.CR3",
        "--to",
        "ssd_hot",
        "--yes",
    ]);
    vault.assert_all_storages_match_db();
    assert!(vault.ssd_hot.join("2026/2026_12_06/HOT_0001.CR3").exists());
}

#[test]
fn e2e_blind_test_regressions_trash_dry_run_check_cmd_and_duplicate_keep() {
    let vault = TestVault::new("blind_test_regressions");

    // 1. Last-copy trash --put -n must report blocked_last_copy (would_apply=0, skipped=1)
    vault.write_file("ssd_hot", "2026/2026_12_06/SOLO_0001.JPG", b"solo-unbacked-jpeg-bytes");
    vault.run_ok_text(&["scan", "ssd_hot"]);

    let dry_put = vault.run_json(&["trash", "--put", "ssd_hot:/2026/2026_12_06/SOLO_0001.JPG", "-n"]);
    assert_eq!(dry_put["would_apply"], 0, "dry-run must not count blocked last-copy as would_apply: {dry_put}");
    assert_eq!(dry_put["skipped"], 1, "dry-run must count blocked last-copy as skipped: {dry_put}");
    assert_eq!(dry_put["items"][0]["status"], "blocked_last_copy");

    // 2. Duplicate within same storage: earlier-registered original keeps priority over shorter later copy
    let orig_bytes = b"original-photo-bytes-for-duplicate-keep-order";
    vault.write_file("ssd_warm", "2025/2025_05_04/IMG_KEEP.JPG", orig_bytes);
    vault.run_ok_text(&["scan", "ssd_warm"]);
    vault.write_file("ssd_warm", "dup/IMG_KEEP.JPG", orig_bytes);
    vault.run_ok_text(&["scan", "ssd_warm"]);

    let dups = vault.run_json(&["duplicates", "ssd_warm"]);
    let group_files = dups["groups"][0]["files"].as_array().unwrap();
    assert_eq!(group_files[0]["recommendation"], "keep");
    assert_eq!(group_files[0]["rel_path"], "2025/2025_05_04/IMG_KEEP.JPG");
    assert_eq!(group_files[1]["recommendation"], "duplicate");
    assert_eq!(group_files[1]["rel_path"], "dup/IMG_KEEP.JPG");

    // 3. Healthy `check` recommendation must point to valid `wingpv stats storage` (not `wingpv storage`)
    vault.run_ok_text(&["backup", "--yes"]);
    let chk = vault.run_json(&["check"]);
    let recs = chk["recommendations"].as_array().unwrap();
    assert!(
        recs.iter().any(|r| r["command"] == "wingpv stats storage"),
        "expected healthy check recommendation `wingpv stats storage`, got: {recs:?}"
    );
}
