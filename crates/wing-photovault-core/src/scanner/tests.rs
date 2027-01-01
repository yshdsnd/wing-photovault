use super::*;
use crate::model::{AccessMode, BackupMode, MediaType, StorageTier};
use std::fs;
use tempfile::tempdir;

#[test]
fn discovers_matching_files_and_skips_excluded_paths() {
    let dir = tempdir().unwrap();
    let keep_dir = dir.path().join("2026").join("2026_11_24").join("100EOSR5");
    let skip_dir = dir.path().join("_Showcase");
    let meta_dir = dir.path().join(META_BACKUP_DIR_NAME);
    let trash_dir = dir.path().join(TRASH_DIR_NAME);
    let quarantine_dir = dir.path().join(QUARANTINE_DIR_NAME);
    fs::create_dir_all(&keep_dir).unwrap();
    fs::create_dir_all(&skip_dir).unwrap();
    fs::create_dir_all(&meta_dir).unwrap();
    fs::create_dir_all(&trash_dir).unwrap();
    fs::create_dir_all(&quarantine_dir).unwrap();

    fs::write(keep_dir.join("IMG_0001.CR3"), b"raw").unwrap();
    fs::write(keep_dir.join("IMG_0001.JPG"), b"jpg").unwrap();
    fs::write(keep_dir.join("._IMG_0001.JPG"), b"appledouble").unwrap();
    fs::write(keep_dir.join(".__MG_1371.JPG"), b"appledouble").unwrap();
    fs::write(keep_dir.join("notes.txt"), b"ignore").unwrap();
    fs::write(skip_dir.join("best.jpg"), b"excluded").unwrap();
    fs::write(meta_dir.join("should_ignore.jpg"), b"meta").unwrap();
    fs::write(trash_dir.join("trashed_ignore.jpg"), b"trash").unwrap();
    fs::write(quarantine_dir.join("quar_ignore.jpg"), b"quar").unwrap();

    let storage = StorageConfig {
        id: "test_ssd".into(),
        root: dir.path().to_path_buf(),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("pc-nvme-test".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![skip_dir],
        remote_scan: None,
    };
    let exts: HashSet<String> = [".jpg", ".cr3"].into_iter().map(String::from).collect();

    let report = discover_storage_files(&storage, &exts, false);
    assert!(report.errors.is_empty());
    assert_eq!(report.files.len(), 2);
    assert!(report
        .files
        .iter()
        .any(|f| f.rel_path == "2026/2026_11_24/100EOSR5/IMG_0001.CR3"));

    // Verify streaming early-stop via ControlFlow::Break
    let mut streamed = 0usize;
    walk_storage_files(&storage, &exts, false, |ev| {
        if ev.is_ok() {
            streamed += 1;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    assert_eq!(streamed, 1);
}
