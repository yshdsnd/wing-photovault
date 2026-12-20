use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indicatif::ProgressBar;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{safe_join_rel_path, verified_copy_file, CopyStatus};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{is_sidecar_extension, HashAlgorithm, StorageTier};
use wing_photovault_core::platform::QUARANTINE_DIR_NAME;
use wing_photovault_db::{
    ConflictFileDetail, Database, JournalEntryInput, JournalOpType, JournalState,
    QuarantineRecordInput,
};

use crate::common::{fmt_vault_path, hash_algo_from_str};

pub(super) fn existing_file(root: &Path, rel_path: &str, role: &str) -> Result<PathBuf> {
    let path = safe_join_rel_path(root, rel_path, false).map_err(|e| anyhow::anyhow!("{e}"))?;
    if !path.is_file() {
        anyhow::bail!("{role} file missing on disk: {}", path.display());
    }
    Ok(path)
}

pub(super) fn quarantine_root(
    cfg: &Config,
    src: &StorageConfig,
    explicit: Option<&Path>,
) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_owned();
    }
    cfg.storages
        .iter()
        .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
        .map(|s| s.root.clone())
        .unwrap_or_else(|| src.root.join(QUARANTINE_DIR_NAME))
}

pub(super) fn build_renamed_rel_path(
    rel_path: &str,
    suffix: &str,
) -> Result<(String, String, String)> {
    let clean_suffix = suffix.trim();
    if clean_suffix.is_empty()
        || clean_suffix.len() > 40
        || !clean_suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        anyhow::bail!(
            "invalid --suffix '{}': must be 1..=40 ASCII alphanumeric, '_', or '-' characters",
            suffix
        );
    }
    let normalized = rel_path.replace('\\', "/");
    let (parent, file_name) = match normalized.rfind('/') {
        Some(idx) => (&normalized[..idx], &normalized[idx + 1..]),
        None => ("", normalized.as_str()),
    };
    if file_name.is_empty() {
        anyhow::bail!("invalid relative path '{}': missing filename", rel_path);
    }

    // Preserve double extensions such as `IMG_0001.CR3.xmp`
    let (stem, ext_part) = match file_name.rfind('.') {
        Some(dot) if dot > 0 => {
            let ext1 = &file_name[dot + 1..];
            let base1 = &file_name[..dot];
            if is_sidecar_extension(&ext1.to_ascii_lowercase()) {
                if let Some(dot2) = base1.rfind('.') {
                    if dot2 > 0 {
                        (&base1[..dot2], &file_name[dot2..])
                    } else {
                        (base1, &file_name[dot..])
                    }
                } else {
                    (base1, &file_name[dot..])
                }
            } else {
                (base1, &file_name[dot..])
            }
        }
        _ => (file_name, ""),
    };

    let new_stem = format!("{stem}{clean_suffix}");
    let new_file_name = format!("{new_stem}{ext_part}");
    let new_rel_path = if parent.is_empty() {
        new_file_name.clone()
    } else {
        format!("{parent}/{new_file_name}")
    };
    Ok((new_rel_path, new_file_name, new_stem))
}

/// Shared single-pair `use-backup` execution used by both single and batch conflict resolution.
///
/// Order: disk-vs-catalog hash verification -> journal `Planned` -> verified copy old src to
/// quarantine -> remove old src -> verified copy backup original to src (with best-effort rollback
/// from quarantine on failure) -> atomic DB + journal `Committed`.
#[allow(clippy::too_many_arguments)]
pub(super) fn execute_conflict_use_backup_pair(
    db: &mut Database,
    host_id: &str,
    default_algo: HashAlgorithm,
    op_group_id: &str,
    src_storage_id: &str,
    src_rel_path: &str,
    src_abs: &Path,
    src_detail: &ConflictFileDetail,
    dst_storage_id: &str,
    dst_rel_path: &str,
    dst_abs: &Path,
    dst_detail: &ConflictFileDetail,
    quarantine_abs: &Path,
    failed_journal_id: Option<i64>,
    spinner: Option<&ProgressBar>,
) -> Result<i64> {
    let src_algo = hash_algo_from_str(src_detail.hash_algo.as_deref(), default_algo);
    let dst_algo = hash_algo_from_str(dst_detail.hash_algo.as_deref(), default_algo);

    let src_disk_hash = hash_file(src_abs, src_algo, false)?.hash_hex;
    if let Some(ref expected) = src_detail.hash_hex {
        if !expected.eq_ignore_ascii_case(&src_disk_hash) {
            anyhow::bail!(
                "source file hash mismatch on disk vs catalog ({} != {}); run `wingpv scan {}` first (Fail Closed)",
                src_disk_hash,
                expected,
                src_storage_id
            );
        }
    }
    let dst_disk_hash = hash_file(dst_abs, dst_algo, false)?.hash_hex;
    if let Some(ref expected) = dst_detail.hash_hex {
        if !expected.eq_ignore_ascii_case(&dst_disk_hash) {
            anyhow::bail!(
                "backup file hash mismatch on disk vs catalog ({} != {}); refusing replacement (Fail Closed)",
                dst_disk_hash,
                expected
            );
        }
    }

    let journal_id = db.insert_journal_entry(&JournalEntryInput {
        op_group_id: op_group_id.to_string(),
        op_type: JournalOpType::ResolveConflict,
        state: JournalState::Planned,
        host_id: Some(host_id.to_string()),
        asset_id: dst_detail.asset_id,
        file_id: Some(src_detail.file_id),
        src_storage_id: Some(dst_storage_id.to_string()),
        src_rel_path: Some(dst_rel_path.to_string()),
        dst_storage_id: Some(src_storage_id.to_string()),
        dst_rel_path: Some(src_rel_path.to_string()),
        expected_algo: Some(dst_algo.as_str().to_string()),
        expected_hash: Some(dst_disk_hash.clone()),
        actual_hash: None,
        byte_size: Some(dst_detail.byte_size),
        error_message: None,
    })?;

    // Step A: Hash-verified copy of old src -> quarantine
    if let Some(sp) = spinner {
        sp.set_message("元ファイルを隔離フォルダへコピー＆ハッシュ検証中...");
    }
    let q_copy = verified_copy_file(
        src_abs,
        quarantine_abs,
        src_algo,
        Some(&src_disk_hash),
        false,
    );
    if !matches!(
        q_copy.status,
        CopyStatus::Copied | CopyStatus::SkippedIdentical
    ) {
        let msg = format!(
            "quarantine copy failed (status={:?}): {}",
            q_copy.status,
            q_copy.detail.as_deref().unwrap_or("")
        );
        let _ = db.update_journal_state(
            journal_id,
            JournalState::Failed,
            q_copy.hash_hex.as_deref(),
            Some(&msg),
        );
        anyhow::bail!("{msg}");
    }

    // Step B: Remove old src ONLY after quarantine copy is verified on disk
    std::fs::remove_file(src_abs).with_context(|| {
        format!(
            "failed to remove old source file after quarantine (safe copy at {})",
            quarantine_abs.display()
        )
    })?;

    // Step C: Hash-verified copy of backup original -> src
    if let Some(sp) = spinner {
        sp.set_message("バックアップ原本を元パスへコピー＆ハッシュ検証中...");
    }
    let restore_copy = verified_copy_file(dst_abs, src_abs, dst_algo, Some(&dst_disk_hash), false);
    if restore_copy.status != CopyStatus::Copied {
        let _ = verified_copy_file(
            quarantine_abs,
            src_abs,
            src_algo,
            Some(&src_disk_hash),
            false,
        );
        let msg = format!(
            "backup copy verification failed (status={:?}): {}",
            restore_copy.status,
            restore_copy.detail.as_deref().unwrap_or("")
        );
        let _ = db.update_journal_state(
            journal_id,
            JournalState::Failed,
            restore_copy.hash_hex.as_deref(),
            Some(&msg),
        );
        anyhow::bail!(
            "{msg}; old source preserved in quarantine: {}",
            quarantine_abs.display()
        );
    }

    let new_meta = std::fs::metadata(src_abs)?;
    let new_byte_size = new_meta.len() as i64;
    let new_mtime_ns = new_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(dst_detail.mtime_ns);
    let src_content_id = src_detail
        .content_id
        .context("source file has no content_id in catalog")?;

    if let Some(sp) = spinner {
        sp.set_message("カタログ DB とジャーナルを更新中...");
    }
    let qrec_id = db.commit_conflict_replace_from_backup(
        &QuarantineRecordInput {
            file_id: src_detail.file_id,
            asset_id: src_detail.asset_id,
            content_id: src_content_id,
            orig_storage_id: src_storage_id.to_string(),
            orig_rel_path: src_rel_path.to_string(),
            orig_role: src_detail.role.clone(),
            quarantine_path: quarantine_abs.to_string_lossy().into_owned(),
            hash_algo: src_algo.as_str().to_string(),
            hash_hex: src_disk_hash,
            byte_size: src_detail.byte_size,
            reason: format!(
                "resolve-conflict: replaced from {}",
                fmt_vault_path(dst_storage_id, dst_rel_path)
            ),
        },
        src_detail.file_id,
        dst_detail.content_id,
        dst_detail.asset_id,
        new_byte_size,
        new_mtime_ns,
        journal_id,
        restore_copy.hash_hex.as_deref().unwrap_or(&dst_disk_hash),
        failed_journal_id,
    )?;
    Ok(qrec_id)
}

/// Shared single-pair `rename` execution used by both single and batch conflict resolution.
///
/// Order: journal `Planned` -> TOCTOU destination check -> atomic `fs::rename` -> DB + journal `Committed`.
#[allow(clippy::too_many_arguments)]
pub(super) fn execute_conflict_rename_pair(
    db: &mut Database,
    host_id: &str,
    op_group_id: &str,
    src_storage_id: &str,
    src_rel_path: &str,
    src_abs: &Path,
    src_detail: &ConflictFileDetail,
    new_rel_path: &str,
    new_file_name: &str,
    new_file_stem: &str,
    new_abs: &Path,
    failed_journal_id: Option<i64>,
) -> Result<()> {
    let journal_id = db.insert_journal_entry(&JournalEntryInput {
        op_group_id: op_group_id.to_string(),
        op_type: JournalOpType::ResolveConflict,
        state: JournalState::Planned,
        host_id: Some(host_id.to_string()),
        asset_id: src_detail.asset_id,
        file_id: Some(src_detail.file_id),
        src_storage_id: Some(src_storage_id.to_string()),
        src_rel_path: Some(src_rel_path.to_string()),
        dst_storage_id: Some(src_storage_id.to_string()),
        dst_rel_path: Some(new_rel_path.to_string()),
        expected_algo: src_detail.hash_algo.clone(),
        expected_hash: src_detail.hash_hex.clone(),
        actual_hash: src_detail.hash_hex.clone(),
        byte_size: Some(src_detail.byte_size),
        error_message: None,
    })?;

    if new_abs.exists() {
        let _ = db.update_journal_state(
            journal_id,
            JournalState::Failed,
            None,
            Some("destination appeared before rename"),
        );
        anyhow::bail!("destination appeared before rename: {}", new_abs.display());
    }
    std::fs::rename(src_abs, new_abs).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            src_abs.display(),
            new_abs.display()
        )
    })?;

    db.commit_conflict_rename_src(
        src_detail.file_id,
        src_storage_id,
        new_rel_path,
        new_file_name,
        new_file_stem,
        journal_id,
        failed_journal_id,
    )?;
    Ok(())
}
