mod common;

use common::TestVault;
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_CORPUS_DIR: &str = r"D:\wingpv-test-corpus";

fn corpus_dir() -> PathBuf {
    std::env::var("WINGPV_TEST_CORPUS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_CORPUS_DIR))
}

fn collect_relative_files(base: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_relative_files(base, &path, out);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push(rel);
        }
    }
}

/// Full end-to-end verification using real camera photos (CR2, CR3, JPG, Enhanced DNG)
/// copied read-only from `D:\wingpv-test-corpus` (or `WINGPV_TEST_CORPUS`) into a
/// fresh, completely isolated temporary vault sandbox.
///
/// Run with:
///   cargo test -p wing-photovault-cli --test e2e_real_corpus -- --ignored --nocapture
#[test]
#[ignore = "requires local real-photo corpus at D:\\wingpv-test-corpus (or WINGPV_TEST_CORPUS)"]
fn e2e_real_corpus_full_lifecycle() {
    let corpus = corpus_dir();
    assert!(
        corpus.is_dir(),
        "Real-photo corpus directory not found: {} (set WINGPV_TEST_CORPUS or populate D:\\wingpv-test-corpus)",
        corpus.display()
    );

    let mut rel_files = Vec::new();
    collect_relative_files(&corpus, &corpus, &mut rel_files);
    rel_files.sort();
    assert!(
        rel_files.len() >= 10,
        "Expected at least 10 real corpus files in {}, found {}",
        corpus.display(),
        rel_files.len()
    );

    let vault = TestVault::new("real_corpus");
    eprintln!(
        "[real_corpus] Sandbox: {} (corpus: {}, {} files)",
        vault.root_dir.display(),
        corpus.display(),
        rel_files.len()
    );

    // Distribute corpus across realistic tiers (read-only copy; corpus is never mutated):
    //   2026/* -> ssd_hot
    //   2025/* -> ssd_warm (includes RAW + JPG + Enhanced DNG `-強化-NR.dng`)
    //   2024/*, 2020/*, 2011/* -> hdd_archive
    //   2011/* -> also copied to nas_ext_ro (read_only external backup)
    for rel in &rel_files {
        let src = corpus.join(rel);
        if rel.starts_with("2026/") {
            vault.copy_from(&src, "ssd_hot", rel);
        } else if rel.starts_with("2025/") {
            vault.copy_from(&src, "ssd_warm", rel);
        } else {
            vault.copy_from(&src, "hdd_archive", rel);
            if rel.starts_with("2011/") {
                vault.copy_from(&src, "nas_ext_ro", rel);
            }
        }
    }

    // 1. Initial scan & EXIF verification
    eprintln!("[real_corpus] Step 1: Initial scan + real EXIF / find verification");
    let scan_summary = vault.run_json(&["scan"]);
    assert_eq!(scan_summary.as_array().unwrap().len(), 5);
    vault.assert_all_storages_match_db();

    // Verify real EXIF camera models were extracted
    for camera in ["R5m2", "R6m2", "6D Mark II", "7D"] {
        let rows = vault.run_json(&["find", "--camera", camera]);
        assert!(
            !rows.as_array().unwrap().is_empty(),
            "Expected real EXIF camera match for '{camera}'"
        );
    }

    // Verify find output formats, leading-slash path anchor, and --added-since
    let find_2025 = vault.run_ok_text(&["find", "--path", "/2025/"]);
    assert!(find_2025.contains("ssd_warm:/2025/2025_05_04/1M5A4235.CR3"));
    assert!(find_2025.contains("ssd_warm:/2025/2025_05_04/1M5A4235-強化-NR.dng"));

    let find_recent = vault.run_json(&["find", "--added-since", "10m"]);
    assert!(find_recent.as_array().unwrap().len() >= rel_files.len());

    // Verify `find --diagnose` reports OK with native EXIF on real CR3, CR2, and JPEG
    for sample in [
        "ssd_warm:/2025/2025_05_04/1M5A4235.CR3",
        "ssd_warm:/2025/2025_05_04/1M5A4235.JPG",
        "hdd_archive:/2020/2020_03_15/IMG_6938.CR2",
    ] {
        let diag = vault.run_ok_text(&["find", sample, "--diagnose"]);
        assert!(
            diag.contains("verdict=OK") && diag.contains("exif=ok") && diag.contains("hash=match"),
            "Expected healthy diagnose (verdict=OK, exif=ok, hash=match) for {sample}, got:\n{diag}"
        );
    }

    // 2. Derivatives detection on real Enhanced DNG (`-強化-NR.dng`)
    eprintln!("[real_corpus] Step 2: Enhanced DNG derivatives detection & link/unlink");
    let deriv_cand = vault.run_ok_text(&["derivatives", "--candidates", "--path", "/2025/"]);
    assert!(
        deriv_cand.contains("1M5A4235-強化-NR.dng") && deriv_cand.contains("1M5A3952-強化-NR.dng"),
        "Expected Enhanced DNGs in derivatives --candidates output:\n{deriv_cand}"
    );
    vault.assert_dry_run_pure(&["derivatives", "--link", "-n"]);
    vault.run_ok_text(&["derivatives", "--link"]);
    vault.assert_all_storages_match_db();

    let deriv_linked = vault.run_ok_text(&["derivatives", "--path", "/2025/"]);
    assert!(
        deriv_linked.contains("1M5A4235-強化-NR.dng") && deriv_linked.contains("1M5A3952-強化-NR.dng"),
        "Expected linked Enhanced DNGs in derivatives list:\n{deriv_linked}"
    );

    vault.assert_dry_run_pure(&[
        "derivatives",
        "ssd_warm:/2025/2025_05_04/1M5A4235-強化-NR.dng",
        "--unlink",
        "-n",
    ]);
    vault.run_ok_text(&[
        "derivatives",
        "ssd_warm:/2025/2025_05_04/1M5A4235-強化-NR.dng",
        "--unlink",
    ]);
    vault.assert_all_storages_match_db();

    // 3. Backup to managed NAS + verify
    eprintln!("[real_corpus] Step 3: Backup to nas_backup + verify");
    vault.assert_dry_run_pure(&["backup", "-n"]);
    vault.run_ok_text(&["backup", "--yes"]);
    vault.assert_all_storages_match_db();

    for st in ["ssd_hot", "ssd_warm", "hdd_archive", "nas_backup"] {
        let v = vault.run_json(&["verify", st]);
        assert_eq!(v[0]["corrupted"], 0, "verify {st} reported corruption: {v}");
        assert_eq!(v[0]["missing"], 0, "verify {st} reported missing: {v}");
    }

    // 4. Real CR2 corruption -> conflict --diagnose --only-corrupt -> resolve use-backup -> quarantine --trash -> trash --clean
    eprintln!("[real_corpus] Step 4: Real CR2 corruption + conflict resolve + quarantine/trash clean");
    let target_rel = "2020/2020_03_15/IMG_6939.CR2";
    let original_bytes = fs::read(corpus.join(target_rel)).unwrap();
    let target_path = vault.hdd_archive.join(target_rel);
    {
        // Zero out the first 4 KiB (TIFF/CR2 header + EXIF) while keeping exact file size
        let mut corrupted = original_bytes.clone();
        for b in corrupted.iter_mut().take(4096) {
            *b = 0;
        }
        fs::write(&target_path, &corrupted).unwrap();
    }

    vault.run_ok_text(&["scan", "hdd_archive", "--full"]);
    let diag_only_corrupt = vault.run_json(&["conflict", "--diagnose", "--only-corrupt"]);
    assert_eq!(
        diag_only_corrupt["total_conflicts"],
        1,
        "Expected --diagnose --only-corrupt to pinpoint corrupted CR2: {diag_only_corrupt}"
    );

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

    // Verify restored CR2 is byte-for-byte identical to the untouched corpus original
    assert_eq!(fs::read(&target_path).unwrap(), original_bytes);
    vault.assert_all_storages_match_db();

    let q_json = vault.run_json(&["quarantine"]);
    let q_id = q_json.as_array().unwrap()[0]["id"].as_i64().unwrap().to_string();
    vault.assert_dry_run_pure(&["quarantine", "--trash", &q_id, "-n"]);
    // Must succeed without --allow-last-copy because it is a replaced conflict remnant
    vault.run_ok_text(&["quarantine", "--trash", &q_id, "--yes"]);
    vault.assert_dry_run_pure(&["trash", "--clean", "-n"]);
    vault.run_ok_text(&["trash", "--clean", "--yes"]);

    // Healthy DB row must remain intact and incremental scan must stay clean
    vault.assert_all_storages_match_db();
    let inc = vault.run_json(&["scan", "hdd_archive"]);
    assert_eq!(inc[0]["files_added"], 0);
    assert_eq!(inc[0]["files_missing"], 0);

    // 5. Tier moves (demote 2026 to warm, promote 2024 to hot, cascade dry-run)
    eprintln!("[real_corpus] Step 5: Tier moves (demote, promote, cascade dry-run)");
    vault.run_ok_text(&["move", "-l"]);
    vault.assert_dry_run_pure(&["move", "--date", "2026", "--to", "warm", "-n"]);
    vault.run_ok_text(&["move", "--date", "2026", "--to", "warm", "--yes"]);
    vault.assert_all_storages_match_db();

    vault.assert_dry_run_pure(&["move", "--date", "2024", "--to", "hot", "-n"]);
    vault.run_ok_text(&["move", "--date", "2024", "--to", "hot", "--yes"]);
    vault.assert_all_storages_match_db();

    vault.assert_dry_run_pure(&["move", "ssd_hot", "--free", "50MB", "--cascade", "-n"]);

    // 6. External delete -> missing -> restore on disk -> incremental scan recovery (NO --full)
    eprintln!("[real_corpus] Step 6: External delete & incremental scan recovery");
    let ext_rel = "2025/2025_05_04/1M5A4235.JPG";
    let ext_path = vault.ssd_warm.join(ext_rel);
    let ext_tmp = vault.root_dir.join("ext_moved_1M5A4235.JPG");
    fs::rename(&ext_path, &ext_tmp).unwrap();

    let scan_miss = vault.run_json(&["scan", "ssd_warm"]);
    assert_eq!(scan_miss[0]["files_missing"], 1);
    let miss_out = vault.run_ok_text(&["missing"]);
    assert!(miss_out.contains("ssd_warm:/2025/2025_05_04/1M5A4235.JPG"));

    fs::rename(&ext_tmp, &ext_path).unwrap();
    let scan_rec = vault.run_json(&["scan", "ssd_warm"]);
    assert_eq!(scan_rec[0]["files_missing"], 0);
    vault.assert_all_storages_match_db();

    // 7. Trash delete + restore round-trip & read_only/external Fail-Closed guard
    eprintln!("[real_corpus] Step 7: Trash restore round-trip & read_only guard");
    let del_target = "hdd_archive:/2011/2011_09_17/_MG_3823.CR2";
    vault.assert_dry_run_pure(&["trash", "--put", del_target, "-n"]);
    vault.run_ok_text(&["trash", "--put", del_target, "--yes"]);
    vault.assert_all_storages_match_db();

    let t_json = vault.run_json(&["trash"]);
    let t_id = t_json["items"].as_array().unwrap()[0]["id"]
        .as_i64()
        .unwrap()
        .to_string();
    vault.run_ok_text(&["trash", "--restore", &t_id, "--yes"]);
    vault.assert_all_storages_match_db();

    let ro_err = vault.run_err(&[
        "trash",
        "--put",
        "nas_ext_ro:/2011/2011_09_17/_MG_3823.CR2",
        "--allow-last-copy",
        "--yes",
    ]);
    assert!(
        ro_err.to_ascii_lowercase().contains("read_only")
            || ro_err.to_ascii_lowercase().contains("external")
            || ro_err.to_ascii_lowercase().contains("refus"),
        "Expected Fail-Closed refusal on nas_ext_ro, got:\n{ro_err}"
    );

    // 8. Final verify across all managed storages
    eprintln!("[real_corpus] Step 8: Final verify across all storages");
    for st in ["ssd_hot", "ssd_warm", "hdd_archive", "nas_backup"] {
        let v = vault.run_json(&["verify", st]);
        assert_eq!(v[0]["corrupted"], 0, "final verify {st} corrupted: {v}");
        assert_eq!(v[0]["missing"], 0, "final verify {st} missing: {v}");
    }
    vault.assert_all_storages_match_db();
    eprintln!("[real_corpus] ALL STEPS PASSED!");
}
