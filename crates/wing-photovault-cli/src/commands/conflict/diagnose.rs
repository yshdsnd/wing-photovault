use std::path::PathBuf;

use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::diagnose::{
    diagnose_file_on_disk, first_diff_offset_bounded, FileDiagnosticReport, FileHealthVerdict,
};
use wing_photovault_core::model::HashAlgorithm;

use crate::common::{fmt_vault_path, parse_hash_algo_str};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ConflictPairDiagnosis {
    pub(crate) verdict: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) first_diff_offset: Option<u64>,
    pub(crate) src_verdict: FileHealthVerdict,
    pub(crate) dst_verdict: FileHealthVerdict,
    pub(crate) src_issues: Vec<String>,
    pub(crate) dst_issues: Vec<String>,
    pub(crate) recommended_action: String,
}

const CONFLICT_DIAG_DIFF_SCAN_CAP_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn diagnose_conflict_pair(
    cfg: &Config,
    src: &wing_photovault_db::ConflictFileDetail,
    dst: &wing_photovault_db::ConflictFileDetail,
) -> ConflictPairDiagnosis {
    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut online_cache: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    diagnose_conflict_pair_cached(&storage_map, &mut online_cache, src, dst)
}

pub(super) fn diagnose_conflict_pair_cached(
    storage_map: &std::collections::HashMap<&str, &StorageConfig>,
    online_cache: &mut std::collections::HashMap<String, bool>,
    src: &wing_photovault_db::ConflictFileDetail,
    dst: &wing_photovault_db::ConflictFileDetail,
) -> ConflictPairDiagnosis {
    let mut inspect_side =
        |side: &wing_photovault_db::ConflictFileDetail| -> (Option<PathBuf>, FileDiagnosticReport) {
            let Some(&st) = storage_map.get(side.storage_id.as_str()) else {
                return (
                    None,
                    FileDiagnosticReport {
                        verdict: FileHealthVerdict::Offline,
                        exists: false,
                        disk_bytes: None,
                        size_matches: None,
                        hash_matches: None,
                        actual_hash: None,
                        format_ok: None,
                        exif_ok: None,
                        zero_filled_head: false,
                        zero_filled_tail: false,
                        issues: vec![format!("storage '{}' is not configured", side.storage_id)],
                    },
                );
            };
            let is_online = *online_cache
                .entry(st.id.clone())
                .or_insert_with(|| st.root.is_dir());
            if !is_online {
                return (
                    None,
                    FileDiagnosticReport {
                        verdict: FileHealthVerdict::Offline,
                        exists: false,
                        disk_bytes: None,
                        size_matches: None,
                        hash_matches: None,
                        actual_hash: None,
                        format_ok: None,
                        exif_ok: None,
                        zero_filled_head: false,
                        zero_filled_tail: false,
                        issues: vec![format!("storage '{}' is offline", side.storage_id)],
                    },
                );
            }
            match safe_join_rel_path(&st.root, &side.rel_path, false) {
                Ok(abs) => {
                    let exp_hash = side.hash_hex.as_deref().map(|h| {
                        let algo = side
                            .hash_algo
                            .as_deref()
                            .map(parse_hash_algo_str)
                            .unwrap_or(HashAlgorithm::Blake3);
                        (algo, h)
                    });
                    let rep = diagnose_file_on_disk(
                        &abs,
                        Some(side.byte_size.max(0) as u64),
                        exp_hash,
                        false,
                    );
                    (Some(abs), rep)
                }
                Err(err) => (
                    None,
                    FileDiagnosticReport {
                        verdict: FileHealthVerdict::Unreadable,
                        exists: false,
                        disk_bytes: None,
                        size_matches: None,
                        hash_matches: None,
                        actual_hash: None,
                        format_ok: None,
                        exif_ok: None,
                        zero_filled_head: false,
                        zero_filled_tail: false,
                        issues: vec![err],
                    },
                ),
            }
        };

    let (src_abs, src_diag) = inspect_side(src);
    let (dst_abs, dst_diag) = inspect_side(dst);

    let diff_off = match (&src_abs, &dst_abs) {
        (Some(a), Some(b)) if src_diag.exists && dst_diag.exists => {
            first_diff_offset_bounded(a, b, CONFLICT_DIAG_DIFF_SCAN_CAP_BYTES)
                .ok()
                .flatten()
        }
        _ => None,
    };

    let src_bad = matches!(
        src_diag.verdict,
        FileHealthVerdict::Corrupt | FileHealthVerdict::HashMismatch
    );
    let dst_bad = matches!(
        dst_diag.verdict,
        FileHealthVerdict::Corrupt | FileHealthVerdict::HashMismatch
    );
    let any_offline = matches!(
        src_diag.verdict,
        FileHealthVerdict::Offline | FileHealthVerdict::Missing | FileHealthVerdict::Unreadable
    ) || matches!(
        dst_diag.verdict,
        FileHealthVerdict::Offline | FileHealthVerdict::Missing | FileHealthVerdict::Unreadable
    );

    let (verdict, recommended_action) = if any_offline {
        (
            "OFFLINE/MISSING",
            "bring both storages online and re-run `wingpv conflict --diagnose`".to_string(),
        )
    } else if src_bad && !dst_bad {
        (
            "SRC CORRUPT",
            format!(
                "wingpv conflict {} --backup {} --resolve use-backup --allow-larger-src -n  (or --resolve trash --allow-last-copy -n)",
                fmt_vault_path(&src.storage_id, &src.rel_path),
                dst.storage_id
            ),
        )
    } else if dst_bad && !src_bad {
        (
            "BAK CORRUPT",
            "DO NOT use-backup (backup copy appears corrupt; inspect backup storage)".to_string(),
        )
    } else if src_bad && dst_bad {
        (
            "BOTH CORRUPT",
            "both copies failed structural check; inspect other backups before modifying"
                .to_string(),
        )
    } else if src.byte_size < dst.byte_size {
        (
            "RESIZED/SHRUNK",
            format!(
                "wingpv conflict {} --backup {} --resolve use-backup -n",
                fmt_vault_path(&src.storage_id, &src.rel_path),
                dst.storage_id
            ),
        )
    } else {
        (
            "BOTH VALID (DIFF)",
            format!(
                "inspect visually, then `--resolve rename` or `--resolve quarantine` (src={})",
                fmt_vault_path(&src.storage_id, &src.rel_path)
            ),
        )
    };

    ConflictPairDiagnosis {
        verdict: verdict.to_string(),
        first_diff_offset: diff_off,
        src_verdict: src_diag.verdict,
        dst_verdict: dst_diag.verdict,
        src_issues: src_diag.issues,
        dst_issues: dst_diag.issues,
        recommended_action,
    }
}

impl ConflictPairDiagnosis {
    pub(super) fn source_is_corrupt(&self) -> bool {
        self.verdict == "SRC CORRUPT"
    }
}
