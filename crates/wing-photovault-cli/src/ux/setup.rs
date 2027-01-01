//! Interactive configuration wizard for `wingpv setup`.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::config_edit::{
    save_config_safely, suggest_failure_domain, suggest_storage_id, StoragePurpose,
};
use wing_photovault_core::model::MediaType;
use wing_photovault_core::platform::{detect_candidate_drives, looks_like_network_path};
use wing_photovault_db::Database;

use super::prompt::{confirm_yes_no, prompt_choice, prompt_line};

pub fn cmd_setup(config_path: &Path) -> Result<()> {
    if !io::stdin().is_terminal() {
        anyhow::bail!("wingpv setup は対話端末 (TTY) から実行してください。");
    }

    println!("============================================================");
    println!("  WING PhotoVault 設定ウィザード (wingpv setup)");
    println!("  設定ファイル: {}", config_path.display());
    println!("============================================================\n");

    let (existing_toml, original_cfg, mut working_cfg) = if config_path.exists() {
        let raw = std::fs::read_to_string(config_path)
            .with_context(|| format!("設定ファイルの読み込みに失敗: {}", config_path.display()))?;
        let cfg = Config::load(config_path)
            .with_context(|| format!("既存設定の検証に失敗: {}", config_path.display()))?;
        println!("既存の設定ファイルを読み込みました（コメントや lens_aliases は保持されます）。\n");
        (Some(raw), Some(cfg.clone()), cfg)
    } else {
        println!("設定ファイルがまだ無いため、新規作成モードで開始します。\n");
        let mut cfg = Config::default();
        wizard_edit_host_and_db(&mut cfg)?;
        println!("\nまず最初のストレージを 1 つ登録しましょう。");
        if let Some(st) = wizard_add_storage(&cfg)? {
            cfg.storages.push(st);
        }
        (None, None, cfg)
    };

    loop {
        print_storage_summary(&working_cfg);
        println!("メニュー:");
        println!("  1. ストレージを追加");
        println!("  2. ストレージを変更");
        println!("  3. ストレージを削除（設定からの除外のみ）");
        println!("  4. ホスト名・DB パスを変更");
        println!("  5. 保存して終了");
        println!("  6. 変更を破棄して終了");

        match prompt_choice("選択", 6, Some(5))? {
            1 => {
                if let Some(st) = wizard_add_storage(&working_cfg)? {
                    working_cfg.storages.push(st);
                    println!("  → 追加しました。\n");
                }
            }
            2 => {
                if working_cfg.storages.is_empty() {
                    println!("  変更できるストレージがありません。\n");
                    continue;
                }
                let idx = prompt_choice(
                    "変更するストレージ番号",
                    working_cfg.storages.len(),
                    Some(1),
                )? - 1;
                if let Some(updated) = wizard_edit_storage(&working_cfg, idx)? {
                    working_cfg.storages[idx] = updated;
                    println!("  → 更新しました。\n");
                }
            }
            3 => {
                if working_cfg.storages.is_empty() {
                    println!("  削除できるストレージがありません。\n");
                    continue;
                }
                println!("  ※ ここでの削除は設定ファイルから外すだけで、DB の記録や実ファイルには一切触れません。");
                let idx = prompt_choice(
                    "除外するストレージ番号",
                    working_cfg.storages.len(),
                    None,
                )? - 1;
                let removed = working_cfg.storages.remove(idx);
                println!("  → '{}' を設定から除外しました。\n", removed.id);
            }
            4 => {
                wizard_edit_host_and_db(&mut working_cfg)?;
            }
            5 => {
                if let Err(err) = working_cfg.validate() {
                    println!("\n[エラー] 設定に問題があります: {err}");
                    println!("修正してから保存してください。\n");
                    continue;
                }
                print_config_diff(original_cfg.as_ref(), &working_cfg);
                if confirm_yes_no("この内容で保存しますか？")? {
                    if working_cfg.general.db_path.try_exists()? {
                        Database::open_read_only(&working_cfg.general.db_path)?;
                    }
                    let bak =
                        save_config_safely(config_path, existing_toml.as_deref(), &working_cfg)
                            .with_context(|| "設定ファイルの保存に失敗しました")?;
                    println!("\n保存しました: {}", config_path.display());
                    if let Some(bak_path) = bak {
                        println!("バックアップ作成: {}", bak_path.display());
                    }
                    println!("\n次のステップ:");
                    println!("  - 初回またはストレージ追加後: wingpv db init && wingpv scan");
                    println!("  - 全体状況の確認          : wingpv check");
                    return Ok(());
                }
                println!("保存をキャンセルしました。メニューに戻ります。\n");
            }
            6 => {
                println!("変更を破棄して終了しました。");
                return Ok(());
            }
            _ => unreachable!(),
        }
    }
}

fn print_storage_summary(cfg: &Config) {
    println!(
        "現在の設定: host={} ({}) / DB={}",
        cfg.host.id,
        cfg.host.name,
        cfg.general.db_path.display()
    );
    if cfg.storages.is_empty() {
        println!("  （ストレージ未登録）\n");
        return;
    }
    println!("登録ストレージ ({} 件):", cfg.storages.len());
    for (i, s) in cfg.storages.iter().enumerate() {
        let workers = s
            .io_workers
            .map(|w| format!(", workers={w}"))
            .unwrap_or_default();
        let state = if s.root.is_dir() { "online" } else { "offline" };
        println!(
            "  {:>2}. {:<18} [{:<7} / {:<4} / {:<9} / {:<8}{}] ({}) {}",
            i + 1,
            s.id,
            s.tier,
            s.media,
            s.access_mode,
            s.backup_mode,
            workers,
            state,
            s.root.display()
        );
    }
    println!();
}

fn wizard_edit_host_and_db(cfg: &mut Config) -> Result<()> {
    println!("--- ホスト・DB・言語設定 ---");
    let host_id = prompt_line("ホスト ID（英数字・ハイフン推奨）", Some(&cfg.host.id))?;
    let host_name = prompt_line("ホスト表示名", Some(&cfg.host.name))?;
    let db_str = cfg.general.db_path.to_string_lossy().into_owned();
    let db_path = prompt_line("SQLite DB パス", Some(&db_str))?;
    let lang = loop {
        let raw = prompt_line("表示言語 (auto / en / ja)", Some(&cfg.general.lang))?;
        let norm = raw.trim().to_ascii_lowercase();
        if matches!(norm.as_str(), "auto" | "en" | "ja" | "jp") {
            break if norm == "jp" { "ja".to_string() } else { norm };
        }
        println!("  auto, en, ja のいずれかを入力してください。");
    };
    cfg.host.id = host_id;
    cfg.host.name = host_name;
    cfg.general.db_path = PathBuf::from(db_path);
    cfg.general.lang = lang;
    println!();
    Ok(())
}

fn wizard_add_storage(cfg: &Config) -> Result<Option<StorageConfig>> {
    println!("\n--- ストレージ追加 ---");
    let root = prompt_storage_root(None)?;
    let purpose = prompt_storage_purpose(StoragePurpose::WorkingHot)?;
    let media = prompt_media_type(&root, None)?;

    let existing_ids: Vec<String> = cfg.storages.iter().map(|s| s.id.clone()).collect();
    let suggested_id = suggest_storage_id(purpose, media, &root, &existing_ids);
    let id = loop {
        let candidate = prompt_line("ストレージ ID", Some(&suggested_id))?;
        if candidate.is_empty() {
            println!("  ID は空にできません。");
            continue;
        }
        if existing_ids.iter().any(|e| e == &candidate) {
            println!("  ID '{candidate}' は既に使われています。別の名前を指定してください。");
            continue;
        }
        break candidate;
    };

    let (tier, access_mode, backup_mode) = purpose.to_technical();
    let suggested_domain = suggest_failure_domain(&cfg.host.id, media, &root);
    let domain = prompt_line("障害ドメイン (failure_domain)", Some(&suggested_domain))?;
    let io_workers = prompt_nas_io_workers(media, None)?;

    Ok(Some(StorageConfig {
        id,
        root,
        media,
        tier,
        access_mode,
        backup_mode,
        failure_domain: (!domain.trim().is_empty()).then_some(domain),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }))
}

fn wizard_edit_storage(cfg: &Config, idx: usize) -> Result<Option<StorageConfig>> {
    let orig = &cfg.storages[idx];
    println!("\n--- ストレージ変更: {} ---", orig.id);
    let root = prompt_storage_root(Some(&orig.root))?;
    let cur_purpose = StoragePurpose::from_storage(orig);
    let purpose = prompt_storage_purpose(cur_purpose)?;
    let media = prompt_media_type(&root, Some(orig.media))?;
    let (tier, access_mode, backup_mode) = purpose.to_technical();

    let cur_domain = orig.failure_domain.as_deref().unwrap_or("");
    let domain = prompt_line("障害ドメイン (failure_domain)", Some(cur_domain))?;
    let io_workers = prompt_nas_io_workers(media, orig.io_workers)?;

    Ok(Some(StorageConfig {
        id: orig.id.clone(),
        root,
        media,
        tier,
        access_mode,
        backup_mode,
        failure_domain: (!domain.trim().is_empty()).then_some(domain),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: orig.volume_id.clone(),
        priority: orig.priority,
        io_workers,
        io_group: orig.io_group.clone(),
        exclude_paths: orig.exclude_paths.clone(),
        remote_scan: None,
    }))
}

fn prompt_storage_root(current: Option<&Path>) -> Result<PathBuf> {
    let drives = detect_candidate_drives();
    if !drives.is_empty() && current.is_none() {
        println!("検出されたドライブ / マウント候補:");
        for (i, d) in drives.iter().enumerate() {
            println!("  {:>2}. {}", i + 1, d.label);
        }
        println!("  ※ 番号を選ぶか、フォルダパス（例: D:\\Photos や \\\\nas\\photos）を直接入力してください。");
    }

    let cur_str = current.map(|p| p.to_string_lossy().into_owned());
    loop {
        let input = prompt_line("ルートパス（または上の番号）", cur_str.as_deref())?;
        if input.is_empty() {
            println!("  パスを入力してください。");
            continue;
        }
        if current.is_none() {
            if let Ok(num) = input.parse::<usize>() {
                if (1..=drives.len()).contains(&num) {
                    let chosen = drives[num - 1].path.to_string_lossy().into_owned();
                    let refined = prompt_line("写真フォルダのフルパス（必要ならサブフォルダを追記）", Some(&chosen))?;
                    return Ok(PathBuf::from(refined));
                }
            }
        }
        return Ok(PathBuf::from(input));
    }
}

fn prompt_storage_purpose(default_purpose: StoragePurpose) -> Result<StoragePurpose> {
    println!("用途を選択してください:");
    let mut default_idx = 1usize;
    for (i, p) in StoragePurpose::ALL.iter().enumerate() {
        if *p == default_purpose {
            default_idx = i + 1;
        }
        println!("  {}. {}", i + 1, p.label_ja());
    }
    let choice = prompt_choice("用途番号", StoragePurpose::ALL.len(), Some(default_idx))?;
    Ok(StoragePurpose::ALL[choice - 1])
}

fn prompt_media_type(root: &Path, current: Option<MediaType>) -> Result<MediaType> {
    if looks_like_network_path(root) {
        println!("  → ネットワークパスを検出したため media = nas に設定します。");
        return Ok(MediaType::Nas);
    }
    let options = [
        (MediaType::Nvme, "NVMe SSD（高速）"),
        (MediaType::Ssd, "SATA SSD"),
        (MediaType::Hdd, "HDD"),
        (MediaType::Nas, "NAS / ネットワークドライブ"),
        (MediaType::Removable, "USB 外付け / リムーバブル"),
    ];
    let default_idx = current
        .and_then(|cur| options.iter().position(|(m, _)| *m == cur).map(|i| i + 1))
        .unwrap_or(1);
    println!("メディア種別を選択してください:");
    for (i, (_, label)) in options.iter().enumerate() {
        println!("  {}. {}", i + 1, label);
    }
    let choice = prompt_choice("メディア番号", options.len(), Some(default_idx))?;
    Ok(options[choice - 1].0)
}

fn prompt_nas_io_workers(media: MediaType, current: Option<usize>) -> Result<Option<usize>> {
    if media != MediaType::Nas {
        return Ok(current);
    }
    let cur_hint = current
        .map(|w| w.to_string())
        .unwrap_or_else(|| "auto".to_string());
    if confirm_yes_no(&format!(
        "高性能 NAS（ZFS・10GbE 等）向けに個別 I/O 並列度を設定しますか？ (現在: {cur_hint})"
    ))? {
        let def = current.unwrap_or(4).to_string();
        loop {
            let raw = prompt_line("io_workers（1以上の整数、空で auto）", Some(&def))?;
            if raw.eq_ignore_ascii_case("auto") || raw.is_empty() {
                return Ok(None);
            }
            if let Ok(v) = raw.parse::<usize>() {
                if v >= 1 {
                    return Ok(Some(v));
                }
            }
            println!("  1 以上の整数を入力してください。");
        }
    }
    Ok(current)
}

fn print_config_diff(original: Option<&Config>, updated: &Config) {
    println!("\n--- 変更サマリー ---");
    let Some(orig) = original else {
        println!("  [新規作成] ストレージ {} 件", updated.storages.len());
        for s in &updated.storages {
            println!(
                "  + {} ({}, {}, {})",
                s.id,
                s.tier,
                s.media,
                s.root.display()
            );
        }
        println!();
        return;
    };

    if orig.host.id != updated.host.id || orig.host.name != updated.host.name {
        println!(
            "  ~ host: {} ({}) -> {} ({})",
            orig.host.id, orig.host.name, updated.host.id, updated.host.name
        );
    }
    if orig.general.db_path != updated.general.db_path {
        println!(
            "  ~ db_path: {} -> {}",
            orig.general.db_path.display(),
            updated.general.db_path.display()
        );
    }

    let mut any_storage_diff = false;
    for s in &updated.storages {
        match orig.storages.iter().find(|o| o.id == s.id) {
            None => {
                any_storage_diff = true;
                println!("  + 追加: {} ({}, {})", s.id, s.tier, s.root.display());
            }
            Some(o)
                if o.root != s.root
                    || o.media != s.media
                    || o.tier != s.tier
                    || o.access_mode != s.access_mode
                    || o.backup_mode != s.backup_mode
                    || o.failure_domain != s.failure_domain
                    || o.io_workers != s.io_workers =>
            {
                any_storage_diff = true;
                println!("  ~ 変更: {} ({}, {})", s.id, s.tier, s.root.display());
            }
            _ => {}
        }
    }
    for o in &orig.storages {
        if !updated.storages.iter().any(|s| s.id == o.id) {
            any_storage_diff = true;
            println!("  - 除外: {} ({})", o.id, o.root.display());
        }
    }
    if !any_storage_diff && orig.host.id == updated.host.id && orig.host.name == updated.host.name && orig.general.db_path == updated.general.db_path {
        println!("  （変更なし）");
    }
    println!();
}
