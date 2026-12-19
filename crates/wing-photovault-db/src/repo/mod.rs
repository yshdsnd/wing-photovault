//! Catalog queries and operations.
pub(crate) mod assets;
pub mod cutover;
pub(crate) mod journal;
pub(crate) mod metadata;
pub(crate) mod query;
pub(crate) mod recover;
pub(crate) mod retention;
pub(crate) mod scan;
pub(crate) mod schema;
pub(crate) mod storage;
pub(crate) mod time;
pub(crate) mod transfer;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use uuid::Uuid;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::metadata::{
    is_full_frame_crop, resolve_focal_length_35mm, resolve_lens_alias, split_lens_extender,
    Focal35Source,
};
use wing_photovault_core::model::{
    ExtractedMetadata, HashAlgorithm, MediaKind, Presence, ScanManifestRecord, StorageStatus,
};

use crate::error::{DbError, DbResult};
use crate::model::*;
mod derivatives;
mod scan_index;
use crate::Database;
use assets::bump_catalog_generation;
use journal::transition_journal_state_in_tx;
pub use scan_index::ScanIndex;
use stats::append_stats_asset_where;
mod catalog;
#[cfg(test)]
mod product_tests;
mod reports;
mod retention_records;
mod selection;
mod stats;
mod writes;

pub use assets::{
    AssetRedirectRow, AssetRow, CreateAssetInput, MembershipChangeReport, MergeAssetReport,
    ResolvedAsset, UnlinkContentReport,
};
pub use journal::{JournalConsistencyReport, JournalPendingRow};
pub use metadata::{
    CaptureOverrideValue, MetadataField, MetadataOverrideRow, MetadataValue, OffsetConflict,
    RecomputeAssetReport,
};
pub use recover::{
    EntityObservation, JournalReferenceMismatch, MigrationReadinessReport, OwnedTmpCandidate,
    RecoverAction, RecoverEntryReport, RecoverReport, RecoverRequest, RetainedArtifact,
};
pub use retention::{
    ActiveRetentionRow, DeleteRetainedOutcome, DeleteRetainedRequest, PutToRetentionOutcome,
    PutToRetentionRequest, QuarantineToTrashOutcome, QuarantineToTrashRequest,
    RestoreConflictChoice, RestoreConflictReason, RestoreRetainedOutcome, RestoreRetainedRequest,
    RetentionEntityStatus, RetentionHistoryRow, RetentionKind, RetentionObservation,
    RetentionObservationReport, RetentionOutcome,
};
pub use scan::{IngestFileOutcome, IngestFileRequest, UpsertBatchReport};
pub use schema::{MIGRATION_NAME, SCHEMA_SQL, SCHEMA_VERSION};
pub use storage::{
    authorize_storage_operation, execute_fs_probe, IdentityMatchState, IdentityRequirement,
    LegacyLocationRow, MountAssessment, ProbeContext, ProbeObservation, ProbeRecordOutcome,
    ProbeState, StorageConfigRow, StorageMountRow, StoragePolicy,
};
pub use time::{
    extract_matching_exif_offset, format_offset_minutes, format_utc_ns, is_valid_capture_timestamp,
    now_utc_ns, parse_exif_offset_minutes, parse_optional_v10_management_timestamp,
    parse_rfc3339_utc_input, parse_strict_v10_management_timestamp, validate_capture_subsec,
    validate_offset_minutes, CaptureTimestamp, TimeFieldLocation, OFFSET_MINUTES_MAX,
    OFFSET_MINUTES_MIN,
};
pub use transfer::{
    BackupCandidateRow, BackupFileOutcome, BackupFileRequest, MoveFileOutcome, MoveFileRequest,
    StorageVerifyCandidateRow, VerifyAnomaly, VerifyReport, VerifyStorageRequest,
};

/// Compile a user-supplied `--path-regex` pattern with case-insensitive matching by default
/// (override with `(?-i)`) and a bounded NFA/DFA size limit to protect against hostile patterns.
pub fn compile_path_regex(pattern: &str) -> DbResult<regex::Regex> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(DbError::InvalidInput(
            "--path-regex pattern must not be empty".to_string(),
        ));
    }
    regex::RegexBuilder::new(trimmed)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| DbError::InvalidInput(format!("invalid --path-regex '{pattern}': {e}")))
}

/// Iterative O(N*M) glob matcher supporting `*` (0+ chars) and `?` (any 1 char).
fn glob_match_chars(pat: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;
    while t < text.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_idx = Some(p);
            match_idx = t;
            p += 1;
        } else if let Some(si) = star_idx {
            p = si + 1;
            match_idx += 1;
            t = match_idx;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

/// Boundary-aware case-insensitive path prefix + substring/glob (`*`, `?`) matcher
/// for relative catalog paths.
pub fn matches_rel_path_filter(
    rel_path: &str,
    path_prefix: Option<&str>,
    path_contains: Option<&str>,
) -> bool {
    matches_rel_path_filter_with_regex(rel_path, path_prefix, path_contains, None)
}

/// Boundary-aware case-insensitive path prefix + substring/glob (`*`, `?`) + optional regex matcher
/// for relative catalog paths.
pub fn matches_rel_path_filter_with_regex(
    rel_path: &str,
    path_prefix: Option<&str>,
    path_contains: Option<&str>,
    path_regex: Option<&regex::Regex>,
) -> bool {
    let raw_norm = rel_path.replace('\\', "/");
    let norm_path = raw_norm.to_ascii_lowercase();
    if let Some(pfx) = path_prefix {
        let clean = pfx
            .replace('\\', "/")
            .trim_matches('/')
            .to_ascii_lowercase();
        if !clean.is_empty() && norm_path != clean && !norm_path.starts_with(&format!("{clean}/")) {
            return false;
        }
    }
    if let Some(sub) = path_contains {
        let norm_sub = sub.trim().replace('\\', "/").to_ascii_lowercase();
        let anchored = norm_sub.starts_with('/');
        let clean = norm_sub.trim_start_matches('/');
        if !clean.is_empty() {
            let ok = if clean.contains('*') || clean.contains('?') {
                let mut glob = String::with_capacity(clean.len() + 2);
                if !anchored && !clean.starts_with('*') {
                    glob.push('*');
                }
                glob.push_str(clean);
                if clean.ends_with('/') {
                    glob.push('*');
                }
                let pat_chars: Vec<char> = glob.chars().collect();
                let text_chars: Vec<char> = norm_path.chars().collect();
                glob_match_chars(&pat_chars, &text_chars)
            } else if anchored {
                norm_path.starts_with(clean)
            } else {
                norm_path.contains(clean)
            };
            if !ok {
                return false;
            }
        }
    }
    if let Some(re) = path_regex {
        if !re.is_match(&raw_norm) {
            return false;
        }
    }
    true
}

fn normalize_path_prefix(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches('/')
        .trim_end_matches('*')
        .trim_end_matches('/')
        .to_string()
}

fn escape_like_prefix_dir(normalized_prefix: &str) -> String {
    let mut out = String::with_capacity(normalized_prefix.len() + 2);
    for ch in normalized_prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push('/');
    out.push('%');
    out
}

fn escape_like_contains(needle: &str) -> String {
    let norm = needle.trim().replace('\\', "/");
    let anchored = norm.starts_with('/');
    let trimmed = norm.trim_start_matches('/');
    let has_wildcard = trimmed.contains('*') || trimmed.contains('?');
    let mut out = String::with_capacity(trimmed.len() + 2);
    if !anchored && !trimmed.starts_with('*') {
        out.push('%');
    }
    for ch in trimmed.chars() {
        match ch {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    if !has_wildcard || trimmed.ends_with('/') {
        out.push('%');
    }
    out
}

/// Convert a normalized root-anchored glob pattern (`*`, `?`) into a SQL `LIKE` pattern
/// with `\` as the escape character.
fn escape_like_glob_anchored(normalized_pattern: &str) -> String {
    let mut out = String::with_capacity(normalized_pattern.len() + 2);
    for ch in normalized_pattern.chars() {
        match ch {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Append SQL filters for:
/// - `target_path`: `<storage>:<path>` target (exact file or directory prefix when no wildcards;
///   root-anchored glob matching both file paths and directory subtrees when `*` or `?` is present).
/// - `path_contains`: `--path` / `--path-contains` case-insensitive substring or glob (`*`, `?`).
pub(crate) fn append_target_path_and_contains_sql(
    sql: &mut String,
    binds: &mut Vec<rusqlite::types::Value>,
    col: &str,
    target_path: Option<&str>,
    path_contains: Option<&str>,
) {
    if let Some(pfx) = target_path {
        let norm = pfx.replace('\\', "/").trim_matches('/').to_string();
        if !norm.is_empty() {
            if norm.contains('*') || norm.contains('?') {
                let exact_glob = escape_like_glob_anchored(&norm);
                let dir_glob = format!("{exact_glob}/%");
                sql.push_str(&format!(
                    " AND (LOWER({col}) LIKE LOWER(?) ESCAPE '\\' OR LOWER({col}) LIKE LOWER(?) ESCAPE '\\')"
                ));
                binds.push(exact_glob.into());
                binds.push(dir_glob.into());
            } else {
                sql.push_str(&format!(
                    " AND (LOWER({col}) = LOWER(?) OR LOWER({col}) LIKE LOWER(?) ESCAPE '\\')"
                ));
                binds.push(norm.clone().into());
                binds.push(escape_like_prefix_dir(&norm).into());
            }
        }
    }
    if let Some(sub) = path_contains {
        let trimmed = sub.trim();
        if !trimmed.is_empty() {
            sql.push_str(&format!(" AND LOWER({col}) LIKE LOWER(?) ESCAPE '\\'"));
            binds.push(escape_like_contains(trimmed).into());
        }
    }
}

fn dir_key(rel_path: &str) -> String {
    let dir = match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    };
    if cfg!(windows) {
        dir.to_ascii_lowercase()
    } else {
        dir.to_string()
    }
}

fn opt_eq_ci_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.trim().eq_ignore_ascii_case(y.trim()),
        _ => true,
    }
}

/// Normalize camera serial numbers by stripping leading `'0'`s so e.g. `"0310112080"` (CR2)
/// and `"310112080"` (Lightroom/DPP exported JPEG) match cleanly.
fn opt_serial_eq_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => {
            let nx = x.trim().trim_start_matches('0');
            let ny = y.trim().trim_start_matches('0');
            nx == ny
        }
        _ => true,
    }
}

fn normalize_subsec(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let stripped = s.trim_end_matches('0');
    if stripped.is_empty() {
        Some("0".to_string())
    } else {
        Some(stripped.to_string())
    }
}

fn opt_subsec_eq_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (
        normalize_subsec(a.as_deref()),
        normalize_subsec(b.as_deref()),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}
