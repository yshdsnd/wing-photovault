//! Operation-scoped storage safety guards (Fail Closed).
//!
//! Centralizes storage mutation/read policy checks, online checks, expected
//! `.wing-volume-id` resolution (config -> DB), volume identity verification,
//! and physical path protection against nested/overlapping protected roots.

use std::path::{Path, PathBuf};

use anyhow::Result;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{BackupMode, StorageTier};
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::Database;

/// Operation-specific storage access policy (Fail Closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoragePolicy {
    /// Read-only source (e.g., backup restore source, conflict backup source,
    /// archive eviction live backup check). Permits `read_only`, `external`,
    /// `sealed`, and `Backup` storages while still requiring online + volume_id checks.
    ReadSource,
    /// Writable non-backup managed storage (e.g., `import`, `trash --put`,
    /// restore destination, duplicate quarantine source).
    /// Requires `allows_mutation() && tier != StorageTier::Backup`.
    ManagedWrite,
    /// Writable managed storage including Quarantine box (e.g., quarantine box
    /// destination or `trash` box-to-box operations).
    /// Requires `allows_mutation()`.
    MutableStorage,
    /// Writable Hot/Warm/Archive storage for tier moves.
    /// Requires `allows_mutation() && tier != StorageTier::Backup && tier != StorageTier::Quarantine`.
    TierMove,
    /// Writable Archive storage for archive eviction.
    /// Requires `tier == StorageTier::Archive && allows_mutation()`.
    ArchiveEvict,
    /// Writable non-backup managed storage (`backup_mode == None`) for conflict resolution target.
    /// Requires `allows_mutation() && tier != StorageTier::Backup && backup_mode == BackupMode::None`.
    ConflictTarget,
    /// Writable, non-sealed Managed Backup storage for `backup` destination.
    /// Requires `tier == StorageTier::Backup && backup_mode == BackupMode::Managed && allows_backup_write()`.
    BackupWrite,
}

/// Returns true when a storage is protected from general vault writes/mutations
/// (`read_only`, `external`, or `tier = "backup"`).
pub(crate) fn is_protected_storage(st: &StorageConfig) -> bool {
    !st.allows_mutation() || st.tier == StorageTier::Backup
}

/// Pure policy check (no DB or filesystem I/O).
pub(crate) fn check_storage_policy(
    st: &StorageConfig,
    policy: StoragePolicy,
    role_label: &str,
) -> Result<()> {
    match policy {
        StoragePolicy::ReadSource => Ok(()),
        StoragePolicy::ManagedWrite => {
            if is_protected_storage(st) {
                anyhow::bail!(
                    "refusing to write to protected/backup {role_label} storage '{}' (tier={}, access_mode={}, backup_mode={}; Fail Closed)",
                    st.id,
                    st.tier,
                    st.access_mode,
                    st.backup_mode
                );
            }
            Ok(())
        }
        StoragePolicy::MutableStorage => {
            if !st.allows_mutation() {
                anyhow::bail!(
                    "{role_label} storage '{}' is read-only or external (Fail Closed)",
                    st.id
                );
            }
            Ok(())
        }
        StoragePolicy::TierMove => {
            if !st.allows_mutation()
                || st.tier == StorageTier::Backup
                || st.tier == StorageTier::Quarantine
            {
                anyhow::bail!(
                    "refusing tier move: {role_label} storage '{}' is not a writable Hot/Warm/Archive storage (tier={}, access_mode={}, backup_mode={}; Fail Closed)",
                    st.id,
                    st.tier,
                    st.access_mode,
                    st.backup_mode
                );
            }
            Ok(())
        }
        StoragePolicy::ArchiveEvict => {
            if st.tier != StorageTier::Archive || !st.allows_mutation() {
                anyhow::bail!(
                    "refusing archive eviction on {role_label} storage '{}' (tier={}, access_mode={}; Fail Closed)",
                    st.id,
                    st.tier,
                    st.access_mode
                );
            }
            Ok(())
        }
        StoragePolicy::ConflictTarget => {
            if !st.allows_mutation()
                || st.tier == StorageTier::Backup
                || st.backup_mode != BackupMode::None
            {
                anyhow::bail!(
                    "refusing to modify protected/backup {role_label} storage '{}' (access_mode={:?}, tier={:?}, backup_mode={:?}); Fail Closed",
                    st.id,
                    st.access_mode,
                    st.tier,
                    st.backup_mode
                );
            }
            Ok(())
        }
        StoragePolicy::BackupWrite => {
            if st.tier != StorageTier::Backup
                || st.backup_mode != BackupMode::Managed
                || !st.allows_backup_write()
            {
                if st.sealed {
                    anyhow::bail!(
                        "refusing to backup into sealed {role_label} storage '{}': `sealed = true` freezes new writes (keep for coverage & `--restore`)",
                        st.id
                    );
                }
                anyhow::bail!(
                    "refusing to backup into {role_label} storage '{}' (tier={}, backup_mode={}, access_mode={}): destination must be a Managed Backup (tier='backup', backup_mode='managed', access_mode='managed')",
                    st.id,
                    st.tier,
                    st.backup_mode,
                    st.access_mode
                );
            }
            Ok(())
        }
    }
}

/// Fail-Closed online check: requires the configured storage root to be an accessible directory.
pub(crate) fn ensure_storage_online(st: &StorageConfig, role_label: &str) -> Result<()> {
    if !st.root.is_dir() {
        anyhow::bail!(
            "{role_label} storage '{}' is offline/inaccessible ({}; Fail Closed)",
            st.id,
            st.root.display()
        );
    }
    Ok(())
}

/// Resolve the expected `.wing-volume-id` for a storage:
/// config `volume_id` takes precedence, falling back to the DB-recorded `volume_id`.
pub(crate) fn resolve_expected_volume_id(db: &Database, st: &StorageConfig) -> Option<String> {
    st.volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten())
}

/// Fail-Closed `.wing-volume-id` verification using config -> DB resolution.
pub(crate) fn verify_storage_volume(
    db: &Database,
    st: &StorageConfig,
    role_label: &str,
) -> Result<()> {
    let expected_vid = resolve_expected_volume_id(db, st);
    match verify_volume_identity(&st.root, expected_vid.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => Ok(()),
        VolumeCheck::MissingMarker { expected } => anyhow::bail!(
            "{role_label} storage '{}' is missing .wing-volume-id marker (expected '{}'; Fail Closed)",
            st.id,
            expected
        ),
        VolumeCheck::Mismatch { expected, found } => anyhow::bail!(
            "{role_label} storage '{}' volume_id mismatch (expected '{}', found '{}'; Fail Closed)",
            st.id,
            expected,
            found
        ),
    }
}

/// Combined Fail-Closed guard: policy check + online check + `.wing-volume-id` check.
pub(crate) fn guard_storage(
    db: &Database,
    st: &StorageConfig,
    policy: StoragePolicy,
    role_label: &str,
) -> Result<()> {
    check_storage_policy(st, policy, role_label)?;
    ensure_storage_online(st, role_label)?;
    verify_storage_volume(db, st, role_label)?;
    Ok(())
}

/// Canonicalize the nearest existing ancestor of `path`, re-appending non-existent tail segments.
/// Used to detect nested/overlapping roots and aliased paths even when target files/dirs do not yet exist.
pub(crate) fn canonicalize_nearest_existing(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if cur.exists() {
            let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
            for seg in missing_tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                missing_tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

/// Check whether two paths refer to the exact same file on disk (handling Windows case-insensitivity,
/// relative paths, `\\?\` prefixes, and symlink/junction aliases).
pub(crate) fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    canonicalize_nearest_existing(a) == canonicalize_nearest_existing(b)
}

/// Fail-Closed guard: ensure `abs_path` does not fall inside ANY configured protected storage
/// (`read_only`, `external`, or `tier = "backup"`), regardless of storage declaration order
/// or nested/overlapping roots.
pub(crate) fn assert_not_inside_protected_storage(
    abs_path: &Path,
    storages: &[StorageConfig],
) -> Result<()> {
    let probe_canon = canonicalize_nearest_existing(abs_path);
    for st in storages {
        if !is_protected_storage(st) {
            continue;
        }
        let root_canon = canonicalize_nearest_existing(&st.root);
        if probe_canon.strip_prefix(&root_canon).is_ok() {
            anyhow::bail!(
                "refusing to restore into protected storage '{}' (tier={}, access_mode={}, backup_mode={}; Fail Closed)",
                st.id,
                st.tier,
                st.access_mode,
                st.backup_mode
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wing_photovault_core::model::{AccessMode, MediaType, StorageStatus};
    use wing_photovault_core::volume::VOLUME_ID_FILENAME;

    fn mk_storage(
        id: &str,
        root: PathBuf,
        tier: StorageTier,
        access_mode: AccessMode,
        backup_mode: BackupMode,
        sealed: bool,
        volume_id: Option<&str>,
    ) -> StorageConfig {
        StorageConfig {
            id: id.to_string(),
            root,
            media: MediaType::Ssd,
            tier,
            access_mode,
            backup_mode,
            failure_domain: None,
            backup_domain: None,
            sealed,
            min_free_gb: None,
            volume_id: volume_id.map(str::to_string),
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        }
    }

    #[test]
    fn policy_matrix_enforces_fail_closed_constraints() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();

        let hot = mk_storage("hot", root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, None);
        let ro_hot = mk_storage("ro_hot", root.clone(), StorageTier::Hot, AccessMode::ReadOnly, BackupMode::None, false, None);
        let archive = mk_storage("arch", root.clone(), StorageTier::Archive, AccessMode::Managed, BackupMode::None, false, None);
        let quar = mk_storage("quar", root.clone(), StorageTier::Quarantine, AccessMode::Managed, BackupMode::None, false, None);
        let managed_bak = mk_storage("mbak", root.clone(), StorageTier::Backup, AccessMode::Managed, BackupMode::Managed, false, None);
        let sealed_bak = mk_storage("sbak", root.clone(), StorageTier::Backup, AccessMode::Managed, BackupMode::Managed, true, None);
        let ext_bak = mk_storage("ebak", root.clone(), StorageTier::Backup, AccessMode::ReadOnly, BackupMode::External, false, None);

        // ReadSource allows all storage types
        for st in [&hot, &ro_hot, &archive, &quar, &managed_bak, &sealed_bak, &ext_bak] {
            assert!(check_storage_policy(st, StoragePolicy::ReadSource, "src").is_ok());
        }

        // ManagedWrite: allows hot, archive, quar; rejects ro_hot and all backups
        assert!(check_storage_policy(&hot, StoragePolicy::ManagedWrite, "dst").is_ok());
        assert!(check_storage_policy(&archive, StoragePolicy::ManagedWrite, "dst").is_ok());
        assert!(check_storage_policy(&quar, StoragePolicy::ManagedWrite, "dst").is_ok());
        assert!(check_storage_policy(&ro_hot, StoragePolicy::ManagedWrite, "dst").is_err());
        assert!(check_storage_policy(&managed_bak, StoragePolicy::ManagedWrite, "dst").is_err());
        assert!(check_storage_policy(&sealed_bak, StoragePolicy::ManagedWrite, "dst").is_err());
        assert!(check_storage_policy(&ext_bak, StoragePolicy::ManagedWrite, "dst").is_err());

        // MutableStorage: allows any allows_mutation() storage (including Quarantine), rejects read_only/external
        assert!(check_storage_policy(&hot, StoragePolicy::MutableStorage, "st").is_ok());
        assert!(check_storage_policy(&quar, StoragePolicy::MutableStorage, "st").is_ok());
        assert!(check_storage_policy(&ro_hot, StoragePolicy::MutableStorage, "st").is_err());
        assert!(check_storage_policy(&ext_bak, StoragePolicy::MutableStorage, "st").is_err());

        // TierMove: allows Hot/Warm/Archive managed; rejects Quarantine, Backup, ReadOnly
        assert!(check_storage_policy(&hot, StoragePolicy::TierMove, "src").is_ok());
        assert!(check_storage_policy(&archive, StoragePolicy::TierMove, "dst").is_ok());
        assert!(check_storage_policy(&quar, StoragePolicy::TierMove, "dst").is_err());
        assert!(check_storage_policy(&managed_bak, StoragePolicy::TierMove, "dst").is_err());
        assert!(check_storage_policy(&ro_hot, StoragePolicy::TierMove, "src").is_err());

        // ArchiveEvict: only Archive + allows_mutation()
        assert!(check_storage_policy(&archive, StoragePolicy::ArchiveEvict, "arch").is_ok());
        assert!(check_storage_policy(&hot, StoragePolicy::ArchiveEvict, "hot").is_err());
        assert!(check_storage_policy(&managed_bak, StoragePolicy::ArchiveEvict, "bak").is_err());

        // ConflictTarget: allows_mutation() && tier != Backup && backup_mode == None
        let hot_managed_bm = mk_storage("hot_bm", root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::Managed, false, None);
        assert!(check_storage_policy(&hot, StoragePolicy::ConflictTarget, "src").is_ok());
        assert!(check_storage_policy(&hot_managed_bm, StoragePolicy::ConflictTarget, "src").is_err());
        assert!(check_storage_policy(&managed_bak, StoragePolicy::ConflictTarget, "src").is_err());
        assert!(check_storage_policy(&ro_hot, StoragePolicy::ConflictTarget, "src").is_err());

        // BackupWrite: only Backup + Managed + !sealed
        assert!(check_storage_policy(&managed_bak, StoragePolicy::BackupWrite, "dst").is_ok());
        assert!(check_storage_policy(&sealed_bak, StoragePolicy::BackupWrite, "dst").is_err());
        assert!(check_storage_policy(&ext_bak, StoragePolicy::BackupWrite, "dst").is_err());
        assert!(check_storage_policy(&hot, StoragePolicy::BackupWrite, "dst").is_err());
    }

    #[test]
    fn guard_storage_enforces_online_and_volume_id_from_config_or_db() {
        let dir = tempfile::tempdir().unwrap();
        let online_root = dir.path().join("online");
        std::fs::create_dir_all(&online_root).unwrap();
        let offline_root = dir.path().join("offline_missing");

        let db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host 1", "windows").unwrap();

        // 1. Offline storage is rejected even for ReadSource
        let offline_st = mk_storage("off", offline_root, StorageTier::Backup, AccessMode::ReadOnly, BackupMode::External, false, None);
        assert!(guard_storage(&db, &offline_st, StoragePolicy::ReadSource, "backup").is_err());

        // 2. Config volume_id: missing marker -> err, mismatch -> err, match -> ok
        let st_cfg_vid = mk_storage("s1", online_root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, Some("VOL-A"));
        assert!(guard_storage(&db, &st_cfg_vid, StoragePolicy::ManagedWrite, "dst").is_err());

        std::fs::write(online_root.join(VOLUME_ID_FILENAME), "VOL-WRONG\n").unwrap();
        assert!(guard_storage(&db, &st_cfg_vid, StoragePolicy::ManagedWrite, "dst").is_err());

        std::fs::write(online_root.join(VOLUME_ID_FILENAME), "VOL-A\n").unwrap();
        assert!(guard_storage(&db, &st_cfg_vid, StoragePolicy::ManagedWrite, "dst").is_ok());

        // 3. DB-recorded volume_id fallback when config volume_id is None
        let st_db_vid = mk_storage("s2", online_root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, None);
        db.upsert_storage(&st_db_vid, "h1", StorageStatus::Online).unwrap();
        db.register_storage_volume_id("s2", "VOL-DB").unwrap();
        // Currently marker is VOL-A != VOL-DB -> must fail closed!
        assert!(guard_storage(&db, &st_db_vid, StoragePolicy::ConflictTarget, "src").is_err());

        std::fs::write(online_root.join(VOLUME_ID_FILENAME), "VOL-DB\n").unwrap();
        assert!(guard_storage(&db, &st_db_vid, StoragePolicy::ConflictTarget, "src").is_ok());
    }

    #[test]
    fn protected_root_detection_handles_nested_and_aliased_paths() {
        let dir = tempfile::tempdir().unwrap();
        let hot_root = dir.path().join("hot");
        let nested_bak_root = hot_root.join("nested_backup");
        std::fs::create_dir_all(&nested_bak_root).unwrap();

        let hot = mk_storage("hot", hot_root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, None);
        let bak = mk_storage("bak", nested_bak_root.clone(), StorageTier::Backup, AccessMode::ReadOnly, BackupMode::External, false, None);

        // Non-existent target inside nested protected backup must be rejected regardless of order
        let target_in_bak = nested_bak_root.join("2026").join("IMG_0001.JPG");
        assert!(assert_not_inside_protected_storage(&target_in_bak, &[hot.clone(), bak.clone()]).is_err());
        assert!(assert_not_inside_protected_storage(&target_in_bak, &[bak.clone(), hot.clone()]).is_err());

        // Aliased path using `..` segment into protected backup must also be rejected
        let aliased = hot_root.join("sub").join("..").join("nested_backup").join("IMG_0002.JPG");
        std::fs::create_dir_all(hot_root.join("sub")).unwrap();
        assert!(assert_not_inside_protected_storage(&aliased, &[hot.clone(), bak.clone()]).is_err());

        // Safe target inside hot (outside nested backup) is allowed
        let safe_target = hot_root.join("2026").join("IMG_0003.JPG");
        assert!(assert_not_inside_protected_storage(&safe_target, &[hot, bak]).is_ok());
    }
}
