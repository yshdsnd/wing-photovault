use super::*;

#[test]
fn round_trips_windows_paths_and_enforces_external_backup_read_only() {
    let mut draft = ConfigDraft {
        host_id: "main-pc".into(),
        host_name: "Main Windows PC".into(),
        db_path: r"C:\Users\yoshi\wing-photovault.db".into(),
        ..Default::default()
    };

    let mut nas = StorageDraft::new_external_nas(1);
    nas.access_mode = AccessMode::Managed; // Should be forced back to ReadOnly
    nas.enforce_invariants();
    assert_eq!(nas.access_mode, AccessMode::ReadOnly);

    let mut ssd = StorageDraft::new_managed(1);
    ssd.id = "ssd_hot_g".into();
    ssd.root = r"G:\Photos".into();
    ssd.media = MediaType::Nvme;
    ssd.exclude_paths_text = "G:\\Photos\\_Showcase\n".into();

    draft.storages = vec![ssd, nas];
    draft.add_sample_lens_aliases();

    let toml_text = draft.to_toml_string().unwrap();
    let reloaded = ConfigDraft::from_toml_str(&toml_text).unwrap();

    assert_eq!(reloaded.storages.len(), 2);
    assert_eq!(reloaded.storages[0].root, r"G:\Photos");
    assert_eq!(reloaded.storages[1].root, r"\\eagle\photos");
    assert_eq!(reloaded.storages[1].access_mode, AccessMode::ReadOnly);
    assert_eq!(reloaded.lens_aliases.len(), 8);
}

#[test]
fn wizard_save_preserves_comments_and_lens_aliases() {
    let original = r#"# ユーザー独自コメント
[host]
id = "ikaros"
name = "Ikaros"

[general]
db_path = "./wing-photovault.db"
lang = "ja"

[exif.lens_aliases]
# 大事なレンズ辞書コメント
"Unknown 100-400mm" = "EF100-400mm f/4.5-5.6L IS USM"

[[storages]]
id = "ssd_hot_j"
root = 'J:\Pictures'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
"#;
    let mut draft = ConfigDraft::from_toml_str(original).unwrap();
    let mut wiz = AddStorageWizard {
        purpose: StoragePurpose::ManagedBackup,
        io_workers_text: "4".into(),
        ..Default::default()
    };
    wiz.set_root_and_infer_media(Path::new(r"\\eagle.local\yoshi\Pictures"));
    assert_eq!(wiz.media, MediaType::Nas);
    let added = StorageDraft::from_wizard(&draft.host_id, &wiz, &draft.existing_storage_ids());
    assert_eq!(added.id, "nas_backup_eagle");
    assert_eq!(added.access_mode, AccessMode::Managed);
    assert_eq!(added.backup_mode, BackupMode::Managed);
    draft.storages.push(added);

    let dir = std::env::temp_dir().join(format!(
        "wingpv_ui_test_{}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&dir);
    let cfg_path = dir.join("wing-photovault.toml");
    fs::write(&cfg_path, original).unwrap();

    let bak = draft.save_safely(&cfg_path).unwrap();
    assert!(bak.is_some());
    let saved = fs::read_to_string(&cfg_path).unwrap();
    assert!(saved.contains("# ユーザー独自コメント"));
    assert!(saved.contains("# 大事なレンズ辞書コメント"));
    assert!(saved.contains("Unknown 100-400mm"));
    assert!(saved.contains("nas_backup_eagle"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_duplicate_storage_ids_and_empty_roots() {
    let mut draft = ConfigDraft {
        storages: vec![StorageDraft::new_managed(1)],
        ..Default::default()
    };
    assert!(draft.validate().is_err()); // empty root

    draft.storages[0].root = r"F:\Photos".into();
    let mut dup = draft.storages[0].clone();
    dup.root = r"G:\Photos".into();
    draft.storages.push(dup);
    assert!(draft.validate().is_err()); // duplicate storage id
}
