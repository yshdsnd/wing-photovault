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

#[test]
fn e2e_adversarial_pr_a_validation_verify_target_and_stats_parity() {
    let vault = TestVault::new("adversarial_pr_a");

    vault.write_file("ssd_hot", "a.jpg", b"payload-a-0001");
    vault.write_file("ssd_hot", "b.jpg", b"payload-b-0002");
    vault.write_file("ssd_hot", "sub/c.jpg", b"payload-c-0003");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    vault.run_ok_text(&["backup", "--yes"]);

    // T06: invalid calendar date (non-leap year Feb 29) must be rejected
    let err_leap = vault.run_err(&["find", "--since", "2025-02-29"]);
    assert!(
        err_leap.to_ascii_lowercase().contains("invalid"),
        "expected invalid calendar date error, got:\n{err_leap}"
    );

    // T07: inverted date range (since > until) must be rejected
    let err_inv = vault.run_err(&["find", "--since", "2026", "--until", "2024"]);
    assert!(
        err_inv.to_ascii_lowercase().contains("invalid date range"),
        "expected inverted date range error, got:\n{err_inv}"
    );

    // T12: malformed cursor timestamp must be rejected (never silently rewind to page 1)
    let err_cur = vault.run_err(&["find", "ssd_hot", "--cursor", "v1:1:not-a-timestamp"]);
    assert!(
        err_cur.to_ascii_lowercase().contains("invalid cursor"),
        "expected invalid cursor error, got:\n{err_cur}"
    );

    // T14: verify <storage>:<path> checks only the targeted file and detects same-length corruption
    vault.write_file("ssd_hot", "b.jpg", b"payload-b-XXXX");
    let v_single = vault.run_json(&["verify", "ssd_hot:/b.jpg", "-n"]);
    assert_eq!(v_single[0]["checked"], 1, "expected exactly 1 checked file: {v_single}");
    assert_eq!(
        v_single[0]["corrupted"].as_u64().unwrap_or(0)
            + v_single[0]["modified"].as_u64().unwrap_or(0),
        1,
        "expected 1 corrupted/modified anomaly: {v_single}"
    );

    // Restore b.jpg via full scan + conflict resolve + quarantine --trash + trash --clean
    // and confirm M15/M16: `stats` and `check` agree on Unique Contents (no ghost unbacked count).
    vault.run_ok_text(&["scan", "ssd_hot", "--full"]);
    vault.run_ok_text(&[
        "conflict",
        "ssd_hot:/b.jpg",
        "--resolve",
        "use-backup",
        "--backup",
        "nas_backup",
        "--allow-larger-src",
        "--yes",
    ]);
    let q_json = vault.run_json(&["quarantine"]);
    let q_id = q_json[0]["id"].as_i64().unwrap().to_string();
    vault.run_ok_text(&["quarantine", "--trash", &q_id, "--yes"]);
    vault.run_ok_text(&["trash", "--clean", "--yes"]);

    let chk = vault.run_json(&["check"]);
    let st = vault.run_json(&["stats"]);
    assert_eq!(
        st["total_contents"], chk["total_contents"],
        "stats and check total_contents must match: stats={st} check={chk}"
    );
    assert_eq!(st["total_contents"], 3);
    assert_eq!(st["backed_up_contents"], 3);

    // T17: `db restore -n` must use future tense ("would back up to"), not past tense ("backed up to")
    let snap_path = vault.root_dir.join("snap.db");
    let snap_str = snap_path.to_string_lossy().into_owned();
    vault.run_ok_text(&["db", "backup", &snap_str]);
    let restore_dry = vault.run_ok_text(&["db", "restore", &snap_str, "-n"]);
    assert!(
        restore_dry.contains("would back up to") && !restore_dry.contains("backed up to"),
        "expected future-tense preview wording in db restore -n, got:\n{restore_dry}"
    );

    // M14: `journal --cleanup-tmp -n` must show `would_remove 0` in summary line
    let stale_tmp = vault.ssd_hot.join(".wingpv-copy-99999-1.tmp");
    fs::write(&stale_tmp, b"tmp").unwrap();
    let tmp_dry = vault.run_ok_text(&["journal", "ssd_hot", "--cleanup-tmp", "--min-age-mins", "0", "-n"]);
    assert!(
        tmp_dry.contains("would_remove 0"),
        "expected would_remove 0 in cleanup-tmp -n summary, got:\n{tmp_dry}"
    );
    assert!(stale_tmp.exists(), "dry-run must not delete .tmp file");
    let tmp_apply = vault.run_ok_text(&["journal", "ssd_hot", "--cleanup-tmp", "--min-age-mins", "0"]);
    assert!(
        tmp_apply.contains("removed 0"),
        "expected removed 0 in cleanup-tmp apply summary, got:\n{tmp_apply}"
    );
    assert!(stale_tmp.exists(), "a filename does not prove ownership");
}

#[test]
fn e2e_adversarial_pr_b_nonzero_exit_on_partial_failures_and_copy_to_preflight() {
    let vault = TestVault::new("adversarial_pr_b");

    vault.write_file("ssd_hot", "a.jpg", b"payload-alpha-0001");
    vault.write_file("ssd_hot", "left/same.jpg", b"payload-left-1111");
    vault.write_file("ssd_hot", "right/same.jpg", b"payload-right-2222");
    vault.run_ok_text(&["scan", "ssd_hot"]);

    // T15: trash --restore-all with occupied destination must refuse overwrite AND exit non-zero
    vault.run_ok_text(&[
        "trash",
        "ssd_hot:/a.jpg",
        "--put",
        "--allow-last-copy",
        "--yes",
    ]);
    vault.write_file("ssd_hot", "a.jpg", b"occupant-different-bytes");
    let restore_err = vault.run_err(&["trash", "--restore-all", "--yes"]);
    assert!(
        restore_err.contains("finished with 1 error(s)"),
        "expected non-zero error summary on occupied trash restore, got:\n{restore_err}"
    );
    assert_eq!(
        fs::read(vault.ssd_hot.join("a.jpg")).unwrap(),
        b"occupant-different-bytes",
        "occupant file must never be overwritten"
    );

    // T18: manifest import with mixed valid + broken JSONL must import valid line AND exit non-zero
    let seed_jsonl = vault.root_dir.join("seed.jsonl");
    let seed_str = seed_jsonl.to_string_lossy().into_owned();
    vault.run_ok_text(&["manifest", "export", "ssd_hot", &seed_str]);
    let first_line = fs::read_to_string(&seed_jsonl)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let mixed_jsonl = vault.root_dir.join("mixed.jsonl");
    fs::write(&mixed_jsonl, format!("{first_line}\n{{\"broken\":\n")).unwrap();
    let mixed_str = mixed_jsonl.to_string_lossy().into_owned();
    let imp_err = vault.run_err(&["manifest", "import", &mixed_str, "--storage", "nas_ext_ro"]);
    assert!(
        imp_err.contains("rejected 1 invalid/malformed line(s)"),
        "expected non-zero error when manifest import rejects malformed lines, got:\n{imp_err}"
    );

    // T19: find --copy-to --flat with colliding filenames of differing content must exit non-zero
    let flat_dir = vault.root_dir.join("flat_out");
    let flat_str = flat_dir.to_string_lossy().into_owned();
    let flat_err = vault.run_err(&[
        "find",
        "ssd_hot",
        "--path",
        "same.jpg",
        "--flat",
        "--copy-to",
        &flat_str,
    ]);
    assert!(
        flat_err.contains("conflicts=1"),
        "expected non-zero exit with conflicts=1 on flat name collision, got:\n{flat_err}"
    );

    // T20: find --copy-to pointing at an existing regular file must fail in BOTH -n and apply
    let dest_file = vault.root_dir.join("dest_sentinel");
    fs::write(&dest_file, b"sentinel").unwrap();
    let dest_file_str = dest_file.to_string_lossy().into_owned();
    let dry_err = vault.run_err(&[
        "find",
        "ssd_hot:/left/same.jpg",
        "--copy-to",
        &dest_file_str,
        "-n",
    ]);
    assert!(
        dry_err.contains("non-directory"),
        "expected dry-run preflight refusal on existing non-directory destination, got:\n{dry_err}"
    );
    let apply_err = vault.run_err(&[
        "find",
        "ssd_hot:/left/same.jpg",
        "--copy-to",
        &dest_file_str,
    ]);
    assert!(
        apply_err.contains("non-directory"),
        "expected apply refusal on existing non-directory destination, got:\n{apply_err}"
    );
    assert_eq!(fs::read(&dest_file).unwrap(), b"sentinel");
}

#[test]
fn e2e_issue21_quarantine_restore_exit_codes_across_formats() {
    let vault = TestVault::new("issue21_quarantine_restore_exit_codes");
    vault.write_file("ssd_hot", "2026/a.jpg", b"photo-a-bytes");
    vault.write_file("ssd_hot", "2026/b.jpg", b"photo-b-bytes");
    vault.run_ok(&["scan", "ssd_hot"]);

    // Put both files into trash then move both into quarantine (q#1 = a.jpg, q#2 = b.jpg)
    vault.run_ok(&["trash", "--put", "ssd_hot:2026/a.jpg", "--allow-last-copy", "--yes"]);
    vault.run_ok(&["trash", "--put", "ssd_hot:2026/b.jpg", "--allow-last-copy", "--yes"]);
    vault.run_ok(&["trash", "--quarantine-all", "--yes"]);

    // 1. Dry-run to protected backup returns exit 0 (preview) with errors=1 in JSON
    let dry_json = vault.run_json(&[
        "quarantine",
        "--restore",
        "1",
        "--to",
        "nas_ext_ro:2026/a.jpg",
        "-n",
    ]);
    assert_eq!(dry_json["errors"], 1);
    assert_eq!(dry_json["would_restore"], 0);

    // 2. Apply all-failing restore to protected backup MUST exit non-zero in text, json, and jsonl
    for fmt in ["text", "json", "jsonl"] {
        let out = vault.run(&[
            "--format",
            fmt,
            "quarantine",
            "--restore",
            "1",
            "--to",
            "nas_ext_ro:2026/a.jpg",
            "--yes",
        ]);
        assert!(
            !out.status.success(),
            "format={fmt}: expected non-zero exit code on all-failing quarantine --restore, got 0"
        );
        if fmt == "json" {
            let v: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("valid JSON stdout on error");
            assert_eq!(v["restored"], 0);
            assert_eq!(v["errors"], 1);
        }
    }

    // 3. Partial failure: place conflicting file at 2026/b.jpg, then `--restore-all`
    //    -> q#1 restores cleanly, q#2 fails conflict -> exit code MUST be non-zero
    vault.write_file("ssd_hot", "2026/b.jpg", b"conflicting-other-bytes");
    let partial = vault.run(&["--format", "json", "quarantine", "--restore-all", "--yes"]);
    assert!(
        !partial.status.success(),
        "expected non-zero exit code on partial failure in quarantine --restore-all"
    );
    let pv: serde_json::Value =
        serde_json::from_slice(&partial.stdout).expect("valid JSON on partial failure");
    assert_eq!(pv["restored"], 1);
    assert_eq!(pv["errors"], 1);

    // 4. Normal success with `--rename-on-conflict` for remaining quarantined item -> exit code 0
    let ok_json = vault.run_json(&[
        "quarantine",
        "--restore-all",
        "--rename-on-conflict",
        "--yes",
    ]);
    assert_eq!(ok_json["restored"], 1);
    assert_eq!(ok_json["errors"], 0);
}

#[test]
fn e5_backup_and_restore_report_incomplete_without_overwriting() {
    let vault = TestVault::new("e5_conflict");
    vault.write_file("ssd_hot", "ok.jpg", b"healthy");
    let original = vault.write_file("ssd_hot", "occupied.jpg", b"original");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    let occupied = vault.write_file("nas_backup", "occupied.jpg", b"unrelated");
    let output = vault.run(&["--format", "json", "backup", "--to", "nas_backup", "--yes"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["targets"][0]["copied"], 1);
    assert!(!output.status.success());
    assert_eq!(fs::read(original).unwrap(), b"original");
    assert_eq!(fs::read(occupied).unwrap(), b"unrelated");

    let other = vault.write_file("ssd_warm", "ok.jpg", b"keep me");
    let restore = vault.run(&[
        "--format",
        "json",
        "backup",
        "--restore",
        "nas_backup:/ok.jpg",
        "--to",
        "ssd_warm",
        "--yes",
    ]);
    let report: serde_json::Value = serde_json::from_slice(&restore.stdout).unwrap();
    assert_eq!(report["restored"], 0);
    assert!(!restore.status.success());
    assert_eq!(fs::read(other).unwrap(), b"keep me");
}

#[test]
fn e5_capacity_stop_fails_apply_but_allows_preview_and_retry() {
    let vault = TestVault::new("e5_capacity");
    vault.write_file("ssd_hot", "pending.jpg", b"pending");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    let cfg = fs::read_to_string(&vault.config_path).unwrap();
    let limited = cfg.replace(
        "id = \"nas_backup\"",
        "id = \"nas_backup\"\nmin_free_gb = 999999",
    );
    fs::write(&vault.config_path, limited).unwrap();
    let preview = vault.run_json(&["backup", "--to", "nas_backup", "-n"]);
    assert_eq!(preview["targets"][0]["stopped_min_free_gb"], true);
    let out = vault.run(&["backup", "--to", "nas_backup", "--yes"]);
    assert!(!out.status.success());
    assert!(!vault.nas_backup.join("pending.jpg").exists());
    fs::write(&vault.config_path, cfg).unwrap();
    vault.run_ok_text(&["backup", "--to", "nas_backup", "--yes"]);
    assert_eq!(
        fs::read(vault.nas_backup.join("pending.jpg")).unwrap(),
        b"pending"
    );
}

#[test]
fn e5_sqlite_full_does_not_commit_history_before_backup_registration() {
    let vault = TestVault::new("e5_sqlite_full");
    let original = vault.write_file("ssd_hot", "full.jpg", b"protected");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    let db = rusqlite::Connection::open(&vault.db_path).unwrap();
    // Exhaust the fixture's AUTOINCREMENT range to produce SQLITE_FULL without filling a disk.
    let seq: i64 = db
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='files'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.execute(
        "UPDATE sqlite_sequence SET seq=? WHERE name='files'",
        [i64::MAX],
    )
    .unwrap();
    let committed = || -> i64 {
        db.query_row(
            "SELECT count(*) FROM journal_history WHERE state='committed'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let before = committed();
    let output = vault.run(&["backup", "--to", "nas_backup", "--yes"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("database is full"));
    assert_eq!(committed(), before);
    assert_eq!(fs::read(original).unwrap(), b"protected");
    assert_eq!(
        fs::read(vault.nas_backup.join("full.jpg")).unwrap(),
        b"protected"
    );

    db.execute("UPDATE sqlite_sequence SET seq=? WHERE name='files'", [seq])
        .unwrap();
    for _ in 0..2 {
        vault.run_ok_text(&["backup", "--to", "nas_backup", "--yes"]);
        assert_eq!(committed(), before + 1);
        vault.assert_all_storages_match_db();
    }
}

#[test]
fn e6_restore_preview_preserves_closed_wal_target_and_allows_apply() {
    let vault = TestVault::new("e6_restore_preview");
    let snap = vault.root_dir.join("snapshot.db");
    let config = vault.root_dir.join("saved.toml");
    let original = vault.write_file("ssd_hot", "original.jpg", b"first");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    vault.run_ok_text(&["db", "backup", snap.to_str().unwrap()]);
    fs::copy(&vault.config_path, &config).unwrap();

    let extra = vault.write_file("ssd_hot", "extra.jpg", b"second");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    let before = fs::read(&vault.db_path).unwrap();
    let saved = fs::read(&config).unwrap();
    let mut modified = saved.clone();
    modified.extend_from_slice(b"\n# after snapshot\n");
    fs::write(&vault.config_path, &modified).unwrap();

    let restore = [
        "db",
        "restore",
        snap.to_str().unwrap(),
        "--config-from",
        config.to_str().unwrap(),
    ];
    let assert_closed = || {
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut side = vault.db_path.as_os_str().to_owned();
            side.push(suffix);
            assert!(!std::path::Path::new(&side).exists(), "unexpected {suffix}");
        }
    };
    assert_closed();
    let mut preview = restore.to_vec();
    preview.push("-n");
    vault.run_ok_text(&preview);
    assert_closed();
    assert_eq!(fs::read(&vault.db_path).unwrap(), before);
    assert_eq!(fs::read(&vault.config_path).unwrap(), modified);

    vault.run_ok_text(&restore);
    assert_closed();
    assert_eq!(fs::read(&vault.config_path).unwrap(), saved);
    assert_eq!(vault.run_json(&["find"]).as_array().unwrap().len(), 1);
    vault.run_ok_text(&["scan", "ssd_hot"]);
    assert_eq!(vault.run_json(&["find"]).as_array().unwrap().len(), 2);
    assert_eq!(fs::read(original).unwrap(), b"first");
    assert_eq!(fs::read(extra).unwrap(), b"second");
}

#[test]
fn trash_report_keeps_preview_and_partial_failure_separate() {
    let vault = TestVault::new("trash_report");
    vault.write_file("ssd_hot", "a.jpg", b"aaa");
    vault.write_file("ssd_hot", "b.jpg", b"bbbbb");
    vault.run_ok_text(&["scan", "ssd_hot"]);
    for path in ["ssd_hot:/a.jpg", "ssd_hot:/b.jpg"] {
        let put = vault.run_json(&["trash", path, "--put", "--allow-last-copy", "--yes"]);
        assert_eq!(put["succeeded"], 1);
        assert_eq!(put["errors"], 0);
    }
    let before = vault.snapshot();
    let preview = vault.run_json(&["trash", "--restore-all", "--dry-run"]);
    assert_eq!(preview["would_apply"], 2);
    assert_eq!(preview["succeeded"], 0);
    assert_eq!(preview["total_bytes"], 8);
    let lines = vault.run_ok(&["--format", "jsonl", "trash", "--restore-all", "--dry-run"]);
    let items: Vec<serde_json::Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(preview["items"], serde_json::Value::Array(items));
    assert_eq!(before, vault.snapshot());

    vault.write_file("ssd_hot", "a.jpg", b"occupied");
    let out = vault.run(&["--format", "json", "trash", "--restore-all", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["matched"], 2);
    assert_eq!(report["succeeded"], 1);
    assert_eq!(report["errors"], 1);
    assert_eq!(report["would_apply"], 0);
    assert_eq!(report["total_bytes"], 5);
    assert!(String::from_utf8_lossy(&out.stderr).contains("finished with 1 error(s)"));
    assert_eq!(fs::read(vault.ssd_hot.join("a.jpg")).unwrap(), b"occupied");
    assert_eq!(fs::read(vault.ssd_hot.join("b.jpg")).unwrap(), b"bbbbb");
}

#[test]
fn conflict_single_and_batch_agree_on_the_same_backup_pair() {
    let mut diagnoses = Vec::new();
    for (name, target) in [
        ("single", "hdd_archive:/album/a.jpg"),
        ("batch", "hdd_archive:/album/"),
    ] {
        let vault = TestVault::new(name);
        let path = "album/a.jpg";
        let good = b"original backup payload";
        vault.write_file("hdd_archive", path, good);
        vault.run_ok_text(&["scan"]);
        vault.run_ok_text(&["backup", "--yes"]);
        vault.write_file("hdd_archive", path, b"bad");
        vault.run_ok_text(&["scan", "hdd_archive", "--full"]);

        let before = vault.snapshot();
        let list = vault.run_json(&["conflict", target, "--backup", "nas_backup", "--diagnose"]);
        assert_eq!(list["total_conflicts"], 1);
        let diagnosis = &list["items"][0]["diagnosis"];
        assert!(diagnosis["verdict"].is_string());
        diagnoses.push(diagnosis.clone());

        let resolve = |flag| {
            vault.run_json(&[
                "conflict",
                target,
                "--backup",
                "nas_backup",
                "--resolve",
                "use-backup",
                flag,
            ])
        };
        let preview = resolve("-n");
        assert_eq!(preview["dry_run"], true);
        assert_eq!(before, vault.snapshot());
        let result = resolve("--yes");
        assert_eq!(result["dry_run"], false);
        assert_eq!(fs::read(vault.hdd_archive.join(path)).unwrap(), good);
        assert_eq!(fs::read(vault.nas_backup.join(path)).unwrap(), good);
        let remaining = vault.run_json(&["conflict", "--diagnose"]);
        assert_eq!(remaining["total_conflicts"], 0);
        vault.assert_all_storages_match_db();
    }
    assert_eq!(diagnoses[0], diagnoses[1]);
}
