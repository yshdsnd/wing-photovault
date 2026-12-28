use crate::cli::*;
use crate::common::*;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    verified_copy_file, CopyStatus,
};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{
    HashAlgorithm,
    MediaType, StorageTier,
};
use wing_photovault_core::platform::{
    default_app_paths, META_BACKUP_DIR_NAME,
};
use wing_photovault_core::safety_lock::{LockMode, LockRequest, SafetyLockDir};
use wing_photovault_db::Database;

pub(crate) fn cmd_normalize_lenses(config_path: &Path, dry_run: bool, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let mut db = if dry_run {
        if !cfg.general.db_path.exists() {
            anyhow::bail!(
                "database does not exist (dry-run will not create it): {}",
                cfg.general.db_path.display()
            );
        }
        catalog::preview(&cfg)?
    } else {
        catalog::open(&cfg)?
    };

    let report = db.reapply_lens_aliases(&cfg.exif.lens_aliases, dry_run)?;
    if !dry_run && (report.assets_updated + report.contents_updated > 0) {
        refresh_summaries_with_spinner(&db, false);
    }

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            crate::common::print_json(&report)?;
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            let verb = if report.dry_run {
                "would update"
            } else {
                "updated"
            };
            println!(
                "{prefix}Normalized lenses (aliases={}): {verb} assets={} contents={}",
                report.aliases_configured, report.assets_updated, report.contents_updated
            );
            for ch in &report.changes {
                println!(
                    "  - {:?} ({} -> {}): assets={} contents={}",
                    ch.raw_lens,
                    ch.previous_lens.as_deref().unwrap_or("(null)"),
                    ch.normalized_lens.as_deref().unwrap_or("(null)"),
                    ch.assets_affected,
                    ch.contents_affected
                );
            }
        }
    }
    Ok(())
}


pub(crate) struct DbBackupOpts<'a> {
    pub(crate) output: Option<&'a Path>,
    pub(crate) keep: usize,
    pub(crate) mirror: bool,
    pub(crate) mirror_storage: Option<&'a str>,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct DbBackupReport {
    pub(crate) dry_run: bool,
    pub(crate) source_db: String,
    pub(crate) output_path: String,
    pub(crate) snapshot_bytes: u64,
    pub(crate) rotated_out: Vec<String>,
    pub(crate) mirror_storage_id: Option<String>,
    pub(crate) mirror_db_path: Option<String>,
    pub(crate) mirror_config_path: Option<String>,
    pub(crate) mirror_rotated_out: Vec<String>,
}

pub(crate) fn default_db_backup_dir(config_path: &Path, db_path: &Path) -> PathBuf {
    if let Some(app) = default_app_paths() {
        if config_path == app.config_path {
            return app.backup_dir;
        }
    }
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("backups")
}

pub(crate) fn drive_letter_upper(path: &Path) -> Option<u8> {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_uppercase())
    } else {
        None
    }
}

pub(crate) fn select_mirror_storage<'a>(
    cfg: &'a Config,
    db_path: &Path,
    explicit_id: Option<&str>,
) -> Result<&'a StorageConfig> {
    if let Some(id) = explicit_id {
        let st = cfg
            .storages
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow::anyhow!("mirror storage '{id}' not found in config"))?;
        if !st.allows_mutation() {
            anyhow::bail!(
                "Fail Closed: mirror storage '{}' is read_only or external backup and cannot be written",
                st.id
            );
        }
        if !st.root.is_dir() {
            anyhow::bail!(
                "mirror storage '{}' is offline/inaccessible: {}",
                st.id,
                st.root.display()
            );
        }
        return Ok(st);
    }

    let db_drive = drive_letter_upper(db_path);
    let mut candidates: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.allows_mutation() && s.tier != StorageTier::Quarantine && s.root.is_dir()
        })
        .collect();

    if candidates.is_empty() {
        anyhow::bail!(
            "no online writable managed storage available for separate-domain metadata mirror"
        );
    }

    candidates.sort_by_key(|s| {
        let is_different_drive = match (db_drive, drive_letter_upper(&s.root)) {
            (Some(d1), Some(d2)) => d1 != d2,
            (Some(_), None) => true, // UNC / network share is a separate failure domain
            _ => s.media == MediaType::Nas,
        };
        let tier_rank = match s.tier {
            StorageTier::Backup => 0,
            StorageTier::Archive => 1,
            StorageTier::Warm => 2,
            StorageTier::Hot => 3,
            _ => 4,
        };
        (!is_different_drive, tier_rank, s.id.clone())
    });

    Ok(candidates[0])
}

pub(crate) fn rotate_db_snapshots(
    dir: &Path,
    keep: usize,
    pending_new_name: Option<&str>,
    dry_run: bool,
) -> Result<Vec<String>> {
    if keep == 0 || !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with("wing-photovault-") && name.ends_with(".db") {
            names.push((name, entry.path()));
        }
    }
    if let Some(new_name) = pending_new_name {
        if !names.iter().any(|(n, _)| n == new_name) {
            names.push((new_name.to_string(), dir.join(new_name)));
        }
    }
    // Descending lexicographical order matches newest-first YYYYMMDD-HHMMSS timestamps
    names.sort_by(|a, b| b.0.cmp(&a.0));

    let mut removed = Vec::new();
    for (name, path) in names.into_iter().skip(keep) {
        if pending_new_name == Some(name.as_str()) {
            continue;
        }
        if !dry_run && path.exists() {
            std::fs::remove_file(&path)?;
        }
        removed.push(path.to_string_lossy().into_owned());
    }
    Ok(removed)
}

pub(crate) fn cmd_db_backup(config_path: &Path, opts: DbBackupOpts<'_>, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!(
            "database does not exist: {}",
            cfg.general.db_path.display()
        );
    }

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let auto_name = format!("wing-photovault-{stamp}.db");
    let (output_path, is_auto_named) = match opts.output {
        Some(p) => (p.to_path_buf(), false),
        None => (
            default_db_backup_dir(config_path, &cfg.general.db_path).join(&auto_name),
            true,
        ),
    };

    let want_mirror = opts.mirror || opts.mirror_storage.is_some();
    let mirror_st = if want_mirror {
        Some(select_mirror_storage(
            &cfg,
            &cfg.general.db_path,
            opts.mirror_storage,
        )?)
    } else {
        None
    };

    let mut report = DbBackupReport {
        dry_run: opts.dry_run,
        source_db: cfg.general.db_path.to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
        snapshot_bytes: 0,
        rotated_out: Vec::new(),
        mirror_storage_id: mirror_st.map(|s| s.id.clone()),
        mirror_db_path: None,
        mirror_config_path: None,
        mirror_rotated_out: Vec::new(),
    };

    if opts.dry_run {
        Database::open_preview(&cfg.general.db_path)?;
        if is_auto_named {
            if let Some(dir) = output_path.parent() {
                report.rotated_out = rotate_db_snapshots(dir, opts.keep, Some(&auto_name), true)?;
            }
        }
        if let Some(st) = mirror_st {
            let meta_dir = st.root.join(META_BACKUP_DIR_NAME);
            report.mirror_db_path = Some(meta_dir.join(&auto_name).to_string_lossy().into_owned());
            if config_path.is_file() {
                report.mirror_config_path = Some(
                    meta_dir
                        .join("wing-photovault.toml")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            report.mirror_rotated_out =
                rotate_db_snapshots(&meta_dir, opts.keep, Some(&auto_name), true)?;
        }
    } else {
        let db = catalog::open(&cfg)?;
        report.snapshot_bytes = db.backup_to_snapshot(&output_path)?;
        if is_auto_named {
            if let Some(dir) = output_path.parent() {
                report.rotated_out = rotate_db_snapshots(dir, opts.keep, None, false)?;
            }
        }
        if let Some(st) = mirror_st {
            let meta_dir = st.root.join(META_BACKUP_DIR_NAME);
            std::fs::create_dir_all(&meta_dir)?;
            let mirror_db = meta_dir.join(&auto_name);
            let snap_hash = hash_file(&output_path, HashAlgorithm::Blake3, false)?.hash_hex;
            let copy_res = verified_copy_file(
                &output_path,
                &mirror_db,
                HashAlgorithm::Blake3,
                Some(&snap_hash),
                false,
            );
            if !matches!(
                copy_res.status,
                CopyStatus::Copied | CopyStatus::SkippedIdentical
            ) {
                anyhow::bail!(
                    "failed to mirror DB snapshot to {}: {:?}",
                    mirror_db.display(),
                    copy_res.detail
                );
            }
            report.mirror_db_path = Some(mirror_db.to_string_lossy().into_owned());

            if config_path.is_file() {
                let mirror_cfg = meta_dir.join("wing-photovault.toml");
                let cfg_bytes = std::fs::read(config_path)?;
                let tmp_cfg = meta_dir.join(format!(".config-{}.tmp", std::process::id()));
                std::fs::write(&tmp_cfg, &cfg_bytes)?;
                if mirror_cfg.exists() {
                    std::fs::remove_file(&mirror_cfg)?;
                }
                std::fs::rename(&tmp_cfg, &mirror_cfg)?;
                report.mirror_config_path = Some(mirror_cfg.to_string_lossy().into_owned());
            }

            report.mirror_rotated_out = rotate_db_snapshots(&meta_dir, opts.keep, None, false)?;
        }
    }

    match format {
        OutputFormat::Json => crate::common::print_json(&report)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if report.dry_run {
                println!("=== DB Backup Dry-Run (no files created or removed) ===");
            } else {
                println!("=== DB Backup Completed (VACUUM INTO + integrity_check OK) ===");
            }
            println!("Source DB   : {}", report.source_db);
            println!(
                "Snapshot    : {}{}",
                report.output_path,
                if report.snapshot_bytes > 0 {
                    format!(" ({})", human_bytes(report.snapshot_bytes))
                } else {
                    String::new()
                }
            );
            if !report.rotated_out.is_empty() {
                println!(
                    "Rotated old : {} file(s) (keep={})",
                    report.rotated_out.len(),
                    opts.keep
                );
            }
            if let Some(mid) = &report.mirror_storage_id {
                println!("Mirror dest : {mid}");
                if let Some(mp) = &report.mirror_db_path {
                    println!("  DB mirror : {mp}");
                }
                if let Some(mc) = &report.mirror_config_path {
                    println!("  Config    : {mc}");
                }
                if !report.mirror_rotated_out.is_empty() {
                    println!(
                        "  Rotated   : {} file(s)",
                        report.mirror_rotated_out.len()
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct DbRestoreOpts<'a> {
    pub(crate) backup_db: &'a Path,
    pub(crate) to_db: Option<&'a Path>,
    pub(crate) config_from: Option<&'a Path>,
    pub(crate) dry_run: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct DbRestoreReport {
    pub(crate) dry_run: bool,
    pub(crate) source_snapshot: String,
    pub(crate) target_db: String,
    pub(crate) previous_db_backup: Option<String>,
    pub(crate) restored_bytes: u64,
    pub(crate) config_restored_to: Option<String>,
    pub(crate) previous_config_backup: Option<String>,
}

pub(crate) fn cmd_db_restore(
    config_path: &Path,
    opts: DbRestoreOpts<'_>,
    format: OutputFormat,
) -> Result<()> {
    if !opts.backup_db.is_file() {
        anyhow::bail!(
            "backup snapshot does not exist: {}",
            opts.backup_db.display()
        );
    }

    // Fail Closed: verify snapshot integrity BEFORE touching any destination file.
    {
        Database::validate_restore_source(opts.backup_db)
            .with_context(|| format!("failed to open snapshot DB: {}", opts.backup_db.display()))?;
    }

    if let Some(cfg_src) = opts.config_from {
        if !cfg_src.is_file() {
            anyhow::bail!("config backup does not exist: {}", cfg_src.display());
        }
        Config::load(cfg_src)
            .with_context(|| format!("Fail Closed: config backup failed validation: {}", cfg_src.display()))?;
    }

    let target_db = match opts.to_db {
        Some(p) => p.to_path_buf(),
        None => {
            let cfg_src = opts.config_from.unwrap_or(config_path);
            load_config_or_default(cfg_src)?.general.db_path
        }
    };

    if let Some(source) = opts.config_from {
        let config = Config::load(source)?;
        anyhow::ensure!(config.general.db_path == target_db,
            "restored configuration must refer to the selected DB target");
        anyhow::ensure!(config_path != target_db && config_path != opts.backup_db,
            "configuration and DB paths must be separate");
        if config_path.try_exists()? {
            Config::load(config_path)?;
        }
    }
    // Acquire Catalog Exclusive Safety Lock for real restores so any concurrent DB writer
    // (or another restore) fails closed. Dry-run never acquires locks or creates `.locks/`.
    let _catalog_lock = if !opts.dry_run {
        Some(
            SafetyLockDir::for_catalog_db(&target_db)?
                .try_acquire(&LockRequest::new().with_catalog(LockMode::Exclusive))
                .context("refusing to restore database: catalog safety lock is busy")?,
        )
    } else {
        None
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut side=target_db.as_os_str().to_owned();
        side.push(suffix);
        anyhow::ensure!(!std::path::Path::new(&side).try_exists()?, "restore target has sidecar {suffix}");
    }
    let prev_db_bak = if target_db.try_exists()? {
        Database::validate_restore_source(&target_db)?;
        // A live SQLite reader can create WAL sidecars on a closed catalog,
        // causing this restore's own next validation to reject the target.
        Database::open_preview(&target_db)?;
        let mut s = target_db.as_os_str().to_os_string();
        s.push(format!(".pre-restore-{stamp}.bak"));
        Some(PathBuf::from(s))
    } else {
        None
    };

    let mut report = DbRestoreReport {
        dry_run: opts.dry_run,
        source_snapshot: opts.backup_db.to_string_lossy().into_owned(),
        target_db: target_db.to_string_lossy().into_owned(),
        previous_db_backup: prev_db_bak
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        restored_bytes: std::fs::metadata(opts.backup_db)?.len(),
        config_restored_to: opts
            .config_from
            .map(|_| config_path.to_string_lossy().into_owned()),
        previous_config_backup: None,
    };

    if !opts.dry_run {
        if let Some(parent) = target_db.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let expected_target = if let Some(bak) = &prev_db_bak {
            anyhow::ensure!(!bak.try_exists()?, "backup already exists");
            Some(hash_file(&target_db, HashAlgorithm::Blake3, false)?.hash_hex)
        } else {
            None
        };

        // Copy snapshot via temp file + BLAKE3 hash verification before atomic replace.
        let src_hash = hash_file(opts.backup_db, HashAlgorithm::Blake3, false)?.hash_hex;
        let tmp_dst = target_db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(format!(".wingpv-restore-{}.tmp", std::process::id()));
        anyhow::ensure!(!tmp_dst.try_exists()?, "restore temporary path already exists");
        let copy_res = verified_copy_file(
            opts.backup_db,
            &tmp_dst,
            HashAlgorithm::Blake3,
            Some(&src_hash),
            false,
        );
        if copy_res.status != CopyStatus::Copied {
            anyhow::bail!("verified restore copy failed: {:?}", copy_res.detail);
        }

        Database::validate_restore_source(&tmp_dst)?;
        if let Some(bak) = &prev_db_bak {
            Database::validate_restore_source(&target_db)?;
            let actual = hash_file(&target_db, HashAlgorithm::Blake3, false)?.hash_hex;
            anyhow::ensure!(expected_target.as_ref() == Some(&actual), "restore target changed");
            std::fs::hard_link(&target_db, bak)?;
            std::fs::rename(&tmp_dst, &target_db)?;
        } else {
            std::fs::hard_link(&tmp_dst, &target_db)?;
            std::fs::remove_file(&tmp_dst)?;
        }

        // Final integrity check on restored DB
        let restored_db = Database::open_preview(&target_db)?;
        let issues = restored_db.integrity_check()?;
        if !issues.is_empty() {
            anyhow::bail!(
                "restored DB failed post-restore integrity_check: {}",
                issues.join("; ")
            );
        }

        if let Some(cfg_src) = opts.config_from {
            if let Some(parent) = config_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            if config_path.exists() {
                let mut bak = config_path.as_os_str().to_os_string();
                bak.push(format!(".pre-restore-{stamp}.bak"));
                let bak_path = PathBuf::from(bak);
                anyhow::ensure!(!bak_path.try_exists()?, "config backup already exists");
                std::fs::copy(config_path, &bak_path)?;
                report.previous_config_backup = Some(bak_path.to_string_lossy().into_owned());
            }
            std::fs::copy(cfg_src, config_path)?;
        }
    }

    match format {
        OutputFormat::Json => crate::common::print_json(&report)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
        OutputFormat::Text => {
            if report.dry_run {
                println!("=== DB Restore Dry-Run (snapshot integrity_check OK, no files changed) ===");
            } else {
                println!("=== DB Restore Completed (verified & integrity_check OK) ===");
            }
            println!(
                "Snapshot  : {} ({})",
                report.source_snapshot,
                human_bytes(report.restored_bytes)
            );
            println!("Target DB : {}", report.target_db);
            if let Some(bak) = &report.previous_db_backup {
                if report.dry_run {
                    println!("Prev DB   : would back up to {bak}");
                } else {
                    println!("Prev DB   : backed up to {bak}");
                }
            }
            if let Some(cfg_dst) = &report.config_restored_to {
                if report.dry_run {
                    println!("Config    : would restore to {cfg_dst}");
                } else {
                    println!("Config    : restored to {cfg_dst}");
                }
            }
        }
    }
    Ok(())
}
