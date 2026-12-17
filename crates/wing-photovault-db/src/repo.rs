use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
#[cfg(any(test, feature = "legacy-benchmarks"))]
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::metadata::{
    is_full_frame_crop, resolve_focal_length_35mm, resolve_lens_alias, split_lens_extender,
    Focal35Source,
};
use wing_photovault_core::model::{
    ExtractedMetadata, FileRole, HashAlgorithm,
    MediaKind, Presence, ScanManifestRecord, StorageStatus,
};

use crate::error::{DbError, DbResult};
#[cfg(any(test, feature = "legacy-benchmarks"))]
use wing_photovault_core::model::{classify_extension,sidecar_parent_stem};
#[cfg(any(test, feature = "legacy-benchmarks"))]
use crate::migrations::{run_migrations, validate_schema_for_v10};


mod backup;
mod boxes;
mod derivatives;
mod find;
mod journal;
mod scan;
#[cfg(any(test, feature = "legacy-benchmarks"))]
mod standard;
mod product;
pub use product::Catalog;
mod stats;
#[cfg(test)]
mod workloads;

pub use backup::{
    BackupCopyLocation, ConflictFileDetail, SyncBackupCandidateRow, VerifyCandidateRow,
};
pub use boxes::{
    QuarantineRecordInput, QuarantineRecordRow, RestoreCommitMode, TrashRecordInput,
    TrashRecordRow, TrashSummary, VaultRestoreDest,
};
pub use derivatives::{
    DerivativeAmbiguousRow, DerivativeConfidence, DerivativeLinkOptions, DerivativeLinkReport,
    DerivativeMatchRow, UnlinkAffectedFile, UnlinkDerivativePlan, UnlinkDerivativeResult,
};
pub use find::{
    extract_event_folder, summarize_move_folders, CopyCandidateRow, DeleteCandidateRow, FindCursor,
    FindFilter, FindPage, FindRow, MoveCandidateRow, MoveFolderSummary, PruneMissingFilter,
    PruneMissingReport,
};
pub use journal::{JournalEntryInput, JournalFilter, JournalOpType, JournalRow, JournalState};
pub use scan::{
    ExistingFileSig, PairReport, ScanIndex, ScanRunSummary, SidecarConflict, SidecarLinkReport,
    UpsertFileInput,
};
pub use stats::{
    BucketCount, CameraCropSummary, DuplicateFileRow, DuplicateFilter, DuplicateGroup,
    DuplicateReport, Focal35DistributionReport, FocalBucketRow, FocalDistributionReport,
    FocalExactRow, GearHistoryReport, GearTimelineRow, StatsFilter, StatsReport, StatusReport,
    StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage, StorageStatsRow,
    YearStatsRow,
};

#[cfg(any(test, feature = "legacy-benchmarks"))]
pub struct Database {
    conn: Connection,
}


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
        if !clean.is_empty()
            && norm_path != clean
            && !norm_path.starts_with(&format!("{clean}/"))
        {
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


#[derive(Debug, Clone, Serialize)]
pub struct FileCopyLocation {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileDetailRow {
    pub file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_algo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_hex: Option<String>,
    pub mtime_ns: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    pub copies: Vec<FileCopyLocation>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LensAliasChange {
    pub raw_lens: String,
    pub previous_lens: Option<String>,
    pub normalized_lens: Option<String>,
    pub assets_affected: u64,
    pub contents_affected: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NormalizeLensesReport {
    pub dry_run: bool,
    pub aliases_configured: usize,
    pub assets_updated: u64,
    pub contents_updated: u64,
    pub changes: Vec<LensAliasChange>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SeedBenchmarkReport {
    pub files_created: u64,
    pub assets_created: u64,
    pub contents_created: u64,
}


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
    pub fn open(path: &Path) -> DbResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // Inspect any existing database strictly read-only BEFORE opening RW,
        // changing connection PRAGMAs (e.g. journal_mode=WAL), or running DDL.
        if path.try_exists()? {
            preflight_existing_db_for_v10(path, true)?;
        }
        let mut conn = Connection::open(path)?;
        // Re-check before connection configuration in case the file appeared concurrently.
        validate_schema_for_v10(&conn, true)?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Open an existing database strictly in read-only mode (guarantees zero writes for `--dry-run`).
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        // Preflight standalone files with immutable=1 so closed WAL-mode v11/1003/unknown
        // databases are rejected without creating -wal or -shm sidecar files.
        if path.try_exists()? {
            preflight_existing_db_for_v10(path, false)?;
        }
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        validate_schema_for_v10(&conn, false)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> DbResult<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Run SQLite `PRAGMA integrity_check` and return any reported error rows (empty = healthy).
    pub fn integrity_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut issues = Vec::new();
        for row in rows {
            let msg = row?;
            if !msg.eq_ignore_ascii_case("ok") {
                issues.push(msg);
            }
        }
        Ok(issues)
    }

    /// Create a self-contained, WAL-consistent SQLite snapshot at `dst_path` using `VACUUM INTO`,
    /// verify it with `PRAGMA integrity_check`, and atomically rename into place.
    pub fn backup_to_snapshot(&self, dst_path: &Path) -> DbResult<u64> {
        if let Some(parent) = dst_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let file_name = dst_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| DbError::InvalidInput("backup destination must include a file name".into()))?;
        let tmp_name = format!(
            ".{file_name}.wingpv-snap-{}-{}.tmp",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let tmp_path = dst_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(tmp_name);

        if tmp_path.exists() {
            let _ = fs::remove_file(&tmp_path);
        }

        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| DbError::InvalidInput("non-UTF-8 snapshot path is not supported".into()))?;

        if let Err(err) = self.conn.execute("VACUUM INTO ?1", params![tmp_str]) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }

        // Verify the snapshot before publishing it to dst_path (Fail Closed).
        let verify_res = (|| -> DbResult<()> {
            let snap_db = Database::open_read_only(&tmp_path)?;
            let issues = snap_db.integrity_check()?;
            if !issues.is_empty() {
                return Err(DbError::InvalidInput(format!(
                    "snapshot integrity_check failed: {}",
                    issues.join("; ")
                )));
            }
            Ok(())
        })();
        if let Err(err) = verify_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        let byte_size = fs::metadata(&tmp_path)?.len();
        if dst_path.exists() {
            fs::remove_file(dst_path)?;
        }
        fs::rename(&tmp_path, dst_path)?;
        Ok(byte_size)
    }

    /// Return the current monotonic `catalog_generation` counter (0 if pre-v7 schema).
    pub fn catalog_generation(&self) -> DbResult<i64> {
        let res = self.conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'",
            [],
            |r| r.get::<_, i64>(0),
        );
        match res {
            Ok(g) => Ok(g),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                Ok(0)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Increment `catalog_generation` so any cached summaries from earlier generations become stale.
    pub fn bump_catalog_generation(&self) -> DbResult<i64> {
        bump_catalog_generation_conn(&self.conn)
    }

    /// Read a cached summary JSON payload for `cache_key` if it matches the current `catalog_generation`.
    /// Works on read-only connections and gracefully returns `Ok(None)` on pre-v7 DBs or schema drift.
    pub fn read_summary_cache<T: DeserializeOwned>(&self, cache_key: &str) -> DbResult<Option<T>> {
        let has_storage_rows = cache_key == "status" || cache_key.starts_with("stats:");
        // Read timestamps and the cached generation from the same SQLite snapshot.
        let _snapshot = (has_storage_rows && self.conn.is_autocommit())
            .then(|| self.conn.unchecked_transaction())
            .transpose()?;
        let res = self.conn.query_row(
            "SELECT payload_json FROM summary_cache
             WHERE cache_key = ?1 AND generation > 0 AND generation = (
                 SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'
             )",
            params![cache_key],
            |r| r.get::<_, String>(0),
        );
        match res {
            Ok(json) if has_storage_rows => {
                // Heartbeats do not invalidate aggregates. Overlay the small storage
                // table at read time, including for filtered stats and late cache writes.
                let Ok(mut report) = serde_json::from_str::<serde_json::Value>(&json) else {
                    return Ok(None);
                };
                let field = if cache_key == "status" { "storages" } else { "by_storage" };
                if let Some(rows) = report.get_mut(field).and_then(|v| v.as_array_mut()) {
                    let mut stmt = self.conn.prepare("SELECT id, last_seen_at FROM storages")?;
                    let seen = stmt
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
                        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                    for row in rows {
                        let Some(ts) = row["storage_id"].as_str().and_then(|id| seen.get(id)) else {
                            return Ok(None);
                        };
                        row["last_seen_at"] = serde_json::Value::from(ts.clone());
                    }
                }
                Ok(serde_json::from_value(report).ok())
            }
            Ok(json) => Ok(serde_json::from_str::<T>(&json).ok()),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Persist a summary JSON payload into `summary_cache` tagged with the current `catalog_generation`.
    pub fn write_summary_cache<T: Serialize>(&self, cache_key: &str, value: &T) -> DbResult<()> {
        let gen = self.catalog_generation()?;
        if gen <= 0 {
            return Ok(());
        }
        let json = serde_json::to_string(value)
            .map_err(|e| DbError::InvalidInput(format!("failed to serialize summary cache: {e}")))?;
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO summary_cache (cache_key, generation, payload_json, computed_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cache_key) DO UPDATE SET
               generation = excluded.generation,
               payload_json = excluded.payload_json,
               computed_at = excluded.computed_at",
            params![cache_key, gen, json, now],
        )?;
        Ok(())
    }

    /// Best-effort write-back of an on-demand computed summary for read-only CLI commands.
    /// Silently no-ops if the DB is read-only, locked, or its generation has already advanced.
    pub fn try_cache_summary_at_path<T: Serialize>(
        db_path: &Path,
        cache_key: &str,
        expected_generation: i64,
        value: &T,
    ) {
        if expected_generation <= 0 {
            return;
        }
        if let Ok(rw_db) = Database::open(db_path) {
            let _ = rw_db.publish_if_current(expected_generation, || {
                rw_db.write_summary_cache(cache_key, value)
            });
        }
    }

    // Keep expensive reads outside the transaction. A concurrent writer after the
    // generation check makes the snapshot unwritable instead of publishing stale data.
    fn publish_if_current(&self, expected: i64, publish: impl FnOnce() -> DbResult<()>) -> DbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        if self.catalog_generation()? == expected {
            publish()?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Rebuild missing or invalid standard summaries after mutations. Reuse
    /// current entries and publish the replacements together if still current.
    pub fn refresh_standard_summaries(&self) -> DbResult<()> {
        let gen = self.catalog_generation()?;
        if gen <= 0 {
            return Ok(());
        }
        let status = self.read_summary_cache::<StatusReport>("status")?;
        let coverage = self.read_summary_cache::<StorageCoverageReport>("coverage")?;
        let stats = self.read_summary_cache::<StatsReport>("stats:default")?;
        if status.is_some() && coverage.is_some() && stats.is_some() {
            return Ok(());
        }
        if status.is_none() && coverage.is_none() && stats.is_none() {
            if let Some((status, coverage, stats)) = self.combined_summaries()? {
                return self.publish_standard(gen, Some(&status), Some(&coverage), Some(&stats));
            }
        }
        let write_status = status.is_none();
        let status = match status {
            Some(report) => report,
            None => self.status_uncached()?,
        };
        let new_coverage = coverage
            .is_none()
            .then(|| self.storage_coverage_matrix_uncached())
            .transpose()?;
        let new_stats = stats
            .is_none()
            .then(|| self.stats_with_status(&StatsFilter::default(), status.clone()))
            .transpose()?;

        self.publish_standard(
            gen,
            write_status.then_some(&status),
            new_coverage.as_ref(),
            new_stats.as_ref(),
        )
    }

    fn publish_standard(
        &self,
        gen: i64,
        status: Option<&StatusReport>,
        coverage: Option<&StorageCoverageReport>,
        stats: Option<&StatsReport>,
    ) -> DbResult<()> {
        self.publish_if_current(gen, || {
            if let Some(report) = status {
                self.write_summary_cache("status", report)?;
            }
            if let Some(report) = coverage {
                self.write_summary_cache("coverage", report)?;
            }
            if let Some(report) = stats {
                self.write_summary_cache("stats:default", report)?;
            }
            self.conn.execute(
                "DELETE FROM summary_cache WHERE generation < ?1",
                params![gen],
            )?;
            Ok(())
        })
    }

    pub fn upsert_host(&self, host_id: &str, name: &str, os: &str) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               os = excluded.os,
               updated_at = excluded.updated_at",
            params![host_id, name, os, now],
        )?;
        Ok(())
    }

    pub fn upsert_storage(
        &self,
        storage: &StorageConfig,
        host_id: &str,
        status: StorageStatus,
    ) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        let last_seen = if status == StorageStatus::Online {
            Some(now.as_str())
        } else {
            None
        };
        let root_str = storage.root.to_string_lossy();
        let priority = storage.effective_priority();
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn, rusqlite::TransactionBehavior::Immediate,
        )?;
        // Coverage depends on storage identity, ordering, kind and domains,
        // but not on mount paths, access modes or online/offline status.
        let same_coverage: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM storages WHERE id = ?1
                AND media_type = ?2 AND tier = ?3 AND priority = ?4
                AND failure_domain IS COALESCE(?5, failure_domain)
                AND backup_domain IS ?6)",
            params![storage.id, storage.media.as_str(), storage.tier.as_str(),
                    priority, storage.failure_domain, storage.backup_domain],
            |r| r.get(0),
        )?;
        let changed = tx.execute(
            "INSERT INTO storages (
                id, root_path, media_type, tier, priority, volume_id, access_mode, backup_mode,
                status, failure_domain, backup_domain, last_seen_at, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)
             ON CONFLICT(id) DO UPDATE SET
               root_path = excluded.root_path,
               media_type = excluded.media_type,
               tier = excluded.tier,
               priority = excluded.priority,
               volume_id = COALESCE(excluded.volume_id, storages.volume_id),
               access_mode = excluded.access_mode,
               backup_mode = excluded.backup_mode,
               status = excluded.status,
               failure_domain = COALESCE(excluded.failure_domain, storages.failure_domain),
               backup_domain = excluded.backup_domain,
               last_seen_at = COALESCE(excluded.last_seen_at, storages.last_seen_at),
               updated_at = excluded.updated_at
             WHERE storages.root_path IS NOT excluded.root_path
                OR storages.media_type IS NOT excluded.media_type
                OR storages.tier IS NOT excluded.tier
                OR storages.priority IS NOT excluded.priority
                OR storages.volume_id IS NOT COALESCE(excluded.volume_id, storages.volume_id)
                OR storages.access_mode IS NOT excluded.access_mode
                OR storages.backup_mode IS NOT excluded.backup_mode
                OR storages.status IS NOT excluded.status
                OR storages.failure_domain IS NOT COALESCE(excluded.failure_domain, storages.failure_domain)
                OR storages.backup_domain IS NOT excluded.backup_domain",
            params![
                storage.id,
                root_str,
                storage.media.as_str(),
                storage.tier.as_str(),
                priority,
                storage.volume_id,
                storage.access_mode.as_str(),
                storage.backup_mode.as_str(),
                status.as_str(),
                storage.failure_domain,
                storage.backup_domain,
                last_seen,
                now
            ],
        )?;

        if changed == 0 {
            tx.execute(
                "UPDATE storages SET last_seen_at = COALESCE(?1, last_seen_at), updated_at = ?2
                 WHERE id = ?3",
                params![last_seen, now, storage.id],
            )?;
        } else if same_coverage {
            advance_summaries(&tx, SummaryChange::StorageDisplay)?;
        } else {
            advance_summaries(&tx, SummaryChange::Placement)?;
        }
        tx.execute(
            "INSERT INTO storage_mounts (storage_id, host_id, root_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(storage_id, host_id) DO UPDATE SET
               root_path = excluded.root_path,
               updated_at = excluded.updated_at",
            params![storage.id, host_id, root_str, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Return the previously recorded `volume_id` for a storage, if any.
    pub fn get_storage_volume_id(&self, storage_id: &str) -> DbResult<Option<String>> {
        let res: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT volume_id FROM storages WHERE id = ?1",
                params![storage_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res.flatten().filter(|s| !s.trim().is_empty()))
    }

    /// Update `storages.volume_id` when a marker is newly observed on disk.
    pub fn set_storage_volume_id(&self, storage_id: &str, volume_id: &str) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE storages SET volume_id = ?1, updated_at = ?2 WHERE id = ?3",
            params![volume_id, now, storage_id],
        )?;
        Ok(())
    }


    /// Return `(role, presence)` for a cataloged file at `(storage_id, rel_path)`, if any.
    pub fn get_file_role_and_presence(
        &self,
        storage_id: &str,
        rel_path: &str,
    ) -> DbResult<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT role, presence FROM files WHERE storage_id = ?1 AND rel_path = ?2",
                params![storage_id, rel_path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn has_present_file_at(
        &self,
        storage_id: &str,
        rel_path: &str,
        expected_hash: Option<&str>,
    ) -> DbResult<bool> {
        let found: Option<i64> = if let Some(hash) = expected_hash.filter(|h| !h.is_empty()) {
            self.conn
                .query_row(
                    "SELECT 1
                     FROM files f
                     JOIN contents c ON c.id = f.content_id
                     WHERE f.storage_id = ?1
                       AND f.rel_path = ?2
                       AND f.presence = 'present'
                       AND c.hash_hex = ?3
                     LIMIT 1",
                    params![storage_id, rel_path, hash],
                    |r| r.get(0),
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT 1
                     FROM files
                     WHERE storage_id = ?1
                       AND rel_path = ?2
                       AND presence = 'present'
                     LIMIT 1",
                    params![storage_id, rel_path],
                    |r| r.get(0),
                )
                .optional()?
        };
        Ok(found.is_some())
    }


    /// Update a file's presence state (e.g. `Corrupted` or `Missing` detected during `verify`).
    pub fn mark_file_presence(&self, file_id: i64, presence: Presence) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE files SET presence = ?1, updated_at = ?2 WHERE id = ?3",
            params![presence.as_str(), now, file_id],
        )?;
        advance_summaries(&tx, SummaryChange::Placement)?;
        tx.commit()?;
        Ok(())
    }

    /// Find other present copies of the same `content_id` on other files/storages
    /// so `verify` can immediately tell the user whether a healthy backup copy exists.
    pub fn find_healthy_copies_elsewhere(
        &self,
        content_id: i64,
        exclude_file_id: i64,
    ) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT storage_id, rel_path
             FROM files
             WHERE content_id = ?1
               AND id != ?2
               AND presence = 'present'
             ORDER BY storage_id ASC, rel_path ASC",
        )?;
        let rows = stmt.query_map(params![content_id, exclude_file_id], |r| {
            Ok(format!(
                "{}:{}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Phase 2-3: Quarantine & Restore Records (preserving Asset ID)
    // -------------------------------------------------------------------------


    /// Fetch rich per-file catalog details (hash, mtime, verification timestamp, resolution, and all
    /// present copies of the same `content_id` across storages) for `wingpv find --details/--diagnose`.
    pub fn get_file_details_batch(
        &self,
        file_ids: &[i64],
    ) -> DbResult<HashMap<i64, FileDetailRow>> {
        let mut out: HashMap<i64, FileDetailRow> = HashMap::new();
        if file_ids.is_empty() {
            return Ok(out);
        }

        let mut content_ids: HashSet<i64> = HashSet::new();
        for chunk in file_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT f.id, f.content_id, c.hash_algo, c.hash_hex, f.mtime_ns,
                        f.last_seen_at, f.last_verified_at, a.width, a.height
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 LEFT JOIN assets a ON a.id = f.asset_id
                 WHERE f.id IN ({placeholders})"
            );
            let binds: Vec<rusqlite::types::Value> = chunk.iter().map(|&id| id.into()).collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok(FileDetailRow {
                    file_id: r.get(0)?,
                    content_id: r.get(1)?,
                    hash_algo: r.get(2)?,
                    hash_hex: r.get(3)?,
                    mtime_ns: r.get(4)?,
                    last_seen_at: r.get(5)?,
                    last_verified_at: r.get(6)?,
                    width: r.get(7)?,
                    height: r.get(8)?,
                    copies: Vec::new(),
                })
            })?;
            for row in rows {
                let d = row?;
                if let Some(cid) = d.content_id {
                    content_ids.insert(cid);
                }
                out.insert(d.file_id, d);
            }
        }

        if !content_ids.is_empty() {
            let cid_vec: Vec<i64> = content_ids.into_iter().collect();
            let mut copies_by_cid: HashMap<i64, Vec<FileCopyLocation>> = HashMap::new();
            for chunk in cid_vec.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT f.content_id, f.id, f.storage_id, f.rel_path, f.role, f.presence
                     FROM files f
                     WHERE f.content_id IN ({placeholders})
                       AND f.presence = 'present'
                     ORDER BY f.storage_id ASC, f.rel_path ASC"
                );
                let binds: Vec<rusqlite::types::Value> =
                    chunk.iter().map(|&id| id.into()).collect();
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        FileCopyLocation {
                            file_id: r.get(1)?,
                            storage_id: r.get(2)?,
                            rel_path: r.get(3)?,
                            role: r.get(4)?,
                            presence: r.get(5)?,
                        },
                    ))
                })?;
                for row in rows {
                    let (cid, loc) = row?;
                    copies_by_cid.entry(cid).or_default().push(loc);
                }
            }
            for detail in out.values_mut() {
                if let Some(cid) = detail.content_id {
                    if let Some(locs) = copies_by_cid.get(&cid) {
                        detail.copies = locs.clone();
                    }
                }
            }
        }

        Ok(out)
    }

    /// Count how many `present` copies each `content_id` has across all storages (used for conflict majority-vote hints).
    pub fn count_present_copies_by_content_ids(
        &self,
        content_ids: &[i64],
    ) -> DbResult<HashMap<i64, u64>> {
        let mut out: HashMap<i64, u64> = HashMap::new();
        if content_ids.is_empty() {
            return Ok(out);
        }
        for chunk in content_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT content_id, COUNT(*)
                 FROM files
                 WHERE presence = 'present'
                   AND content_id IN ({placeholders})
                 GROUP BY content_id"
            );
            let binds: Vec<rusqlite::types::Value> = chunk.iter().map(|&id| id.into()).collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
            })?;
            for row in rows {
                let (cid, cnt) = row?;
                out.insert(cid, cnt);
            }
        }
        Ok(out)
    }

    /// Count how many `present` copies of `content_id` exist across all storages, optionally excluding `exclude_file_id`.
    pub fn count_present_copies_for_content(
        &self,
        content_id: i64,
        exclude_file_id: Option<i64>,
    ) -> DbResult<u64> {
        let count: i64 = match exclude_file_id {
            Some(fid) => self.conn.query_row(
                "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND presence = 'present' AND id != ?2",
                params![content_id, fid],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND presence = 'present'",
                params![content_id],
                |r| r.get(0),
            )?,
        };
        Ok(count.max(0) as u64)
    }


    /// Stream all present files of a storage (with hash + metadata) to a callback as `ScanManifestRecord`s.
    /// Avoids loading the entire catalog into memory (32-bit and million-file safe).
    pub fn stream_storage_manifest<F>(
        &self,
        storage_id: &str,
        mut on_record: F,
    ) -> DbResult<u64>
    where
        F: FnMut(ScanManifestRecord) -> std::io::Result<()>,
    {
        let mut stmt = self.conn.prepare(
            "SELECT f.storage_id, f.rel_path, f.file_name, f.file_stem, f.ext,
                    f.byte_size, f.mtime_ns, f.ctime_ns,
                    c.media_kind, c.format, c.hash_algo, c.hash_hex, c.partial_hash,
                    m.extractor, m.captured_at, m.captured_subsec,
                    m.camera_make, m.camera_model, m.camera_serial,
                    m.lens_model_raw, m.lens_model,
                    m.focal_length_mm, m.focal_length_35mm, m.f_number,
                    m.shutter_speed_s, m.shutter_speed_str, m.iso, m.exposure_bias,
                    m.width, m.height, m.orientation, m.gps_lat, m.gps_lon,
                    m.duration_ms, m.fps
             FROM files f
             JOIN contents c ON c.id = f.content_id
             LEFT JOIN content_metadata m ON m.content_id = c.id
             WHERE f.storage_id = ?1 AND f.presence = 'present'
             ORDER BY f.id ASC",
        )?;

        let mut rows = stmt.query(params![storage_id])?;
        let mut count = 0u64;

        while let Some(r) = rows.next()? {
            let kind_str: String = r.get(8)?;
            let media_kind = match kind_str.as_str() {
                "image" => MediaKind::Image,
                "raw" => MediaKind::Raw,
                "video" => MediaKind::Video,
                _ => MediaKind::Other,
            };
            let algo_str: String = r.get(10)?;
            let hash_algo = match algo_str.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                _ => HashAlgorithm::Blake3,
            };
            let extractor: Option<String> = r.get(13)?;
            let metadata = extractor.map(|ext_name| ExtractedMetadata {
                extractor: ext_name,
                captured_at: r.get(14).unwrap_or(None),
                captured_subsec: r.get(15).unwrap_or(None),
                captured_offset_minutes: None,
                capture_time_origin: None,
                camera_make: r.get(16).unwrap_or(None),
                camera_model: r.get(17).unwrap_or(None),
                camera_serial: r.get(18).unwrap_or(None),
                lens_model_raw: r.get(19).unwrap_or(None),
                lens_model: r.get(20).unwrap_or(None),
                focal_length_mm: r.get(21).unwrap_or(None),
                focal_length_35mm: r.get(22).unwrap_or(None),
                f_number: r.get(23).unwrap_or(None),
                shutter_speed_s: r.get(24).unwrap_or(None),
                shutter_speed_str: r.get(25).unwrap_or(None),
                iso: r.get(26).unwrap_or(None),
                exposure_bias: r.get(27).unwrap_or(None),
                width: r.get(28).unwrap_or(None),
                height: r.get(29).unwrap_or(None),
                orientation: r.get(30).unwrap_or(None),
                gps_lat: r.get(31).unwrap_or(None),
                gps_lon: r.get(32).unwrap_or(None),
                duration_ms: r.get(33).unwrap_or(None),
                fps: r.get(34).unwrap_or(None),
                raw_json: None,
            });

            let rec = ScanManifestRecord {
                storage_id: r.get(0)?,
                rel_path: r.get(1)?,
                file_name: r.get(2)?,
                file_stem: r.get(3)?,
                ext: r.get(4)?,
                byte_size: r.get::<_, i64>(5)? as u64,
                mtime_ns: r.get(6)?,
                ctime_ns: r.get(7)?,
                media_kind,
                format: r.get(9)?,
                hash_algo,
                hash_hex: r.get(11)?,
                partial_hash: r.get(12)?,
                metadata,
            };

            on_record(rec)?;
            count += 1;
        }

        Ok(count)
    }


    /// Re-apply `[exif.lens_aliases]` to existing `assets` and `content_metadata` rows
    /// using each row's original `lens_model_raw`, without rescanning files.
    ///
    /// - Idempotent and reversible: removing an alias reverts `lens_model` back to trimmed `lens_model_raw`.
    /// - Preserves `lens_model_raw`, Asset IDs, ratings, tags, and physical files.
    /// - When `dry_run` is `true`, performs read-only aggregation and never mutates the DB.
    pub fn reapply_lens_aliases(
        &mut self,
        aliases: &HashMap<String, String>,
        dry_run: bool,
    ) -> DbResult<NormalizeLensesReport> {
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        struct ChangeKey {
            raw: String,
            previous: Option<String>,
            normalized: Option<String>,
        }

        let mut change_buckets: BTreeMap<ChangeKey, (u64, u64)> = BTreeMap::new();
        let mut asset_updates: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut content_updates: BTreeMap<String, Option<String>> = BTreeMap::new();

        {
            let mut stmt = self.conn.prepare(
                "SELECT lens_model_raw, lens_model, COUNT(*)
                 FROM assets
                 WHERE lens_model_raw IS NOT NULL
                 GROUP BY lens_model_raw, lens_model",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (raw, current, cnt) = row?;
                let expected = resolve_lens_alias(&raw, aliases);
                if current != expected {
                    asset_updates.insert(raw.clone(), expected.clone());
                    let key = ChangeKey {
                        raw,
                        previous: current,
                        normalized: expected,
                    };
                    let entry = change_buckets.entry(key).or_insert((0, 0));
                    entry.0 += cnt.max(0) as u64;
                }
            }
        }

        {
            let mut stmt = self.conn.prepare(
                "SELECT lens_model_raw, lens_model, COUNT(*)
                 FROM content_metadata
                 WHERE lens_model_raw IS NOT NULL
                 GROUP BY lens_model_raw, lens_model",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (raw, current, cnt) = row?;
                let expected = resolve_lens_alias(&raw, aliases);
                if current != expected {
                    content_updates.insert(raw.clone(), expected.clone());
                    let key = ChangeKey {
                        raw,
                        previous: current,
                        normalized: expected,
                    };
                    let entry = change_buckets.entry(key).or_insert((0, 0));
                    entry.1 += cnt.max(0) as u64;
                }
            }
        }

        let mut changes: Vec<LensAliasChange> = change_buckets
            .into_iter()
            .map(|(key, (assets_affected, contents_affected))| LensAliasChange {
                raw_lens: key.raw,
                previous_lens: key.previous,
                normalized_lens: key.normalized,
                assets_affected,
                contents_affected,
            })
            .collect();
        changes.sort_by(|a, b| {
            b.assets_affected
                .cmp(&a.assets_affected)
                .then_with(|| b.contents_affected.cmp(&a.contents_affected))
                .then_with(|| a.raw_lens.cmp(&b.raw_lens))
        });

        let (assets_updated, contents_updated) = if dry_run {
            let a_total = changes.iter().map(|c| c.assets_affected).sum();
            let c_total = changes.iter().map(|c| c.contents_affected).sum();
            (a_total, c_total)
        } else if asset_updates.is_empty() && content_updates.is_empty() {
            (0, 0)
        } else {
            let now = Utc::now().to_rfc3339();
            let tx = self.conn.transaction()?;
            let mut a_total = 0u64;
            let mut c_total = 0u64;

            if !asset_updates.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "UPDATE assets
                     SET lens_model = ?1, updated_at = ?2
                     WHERE lens_model_raw = ?3 AND lens_model IS NOT ?1",
                )?;
                for (raw, expected) in &asset_updates {
                    let n = stmt.execute(params![expected.as_deref(), now, raw])?;
                    a_total += n as u64;
                }
            }

            if !content_updates.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "UPDATE content_metadata
                     SET lens_model = ?1
                     WHERE lens_model_raw = ?2 AND lens_model IS NOT ?1",
                )?;
                for (raw, expected) in &content_updates {
                    let n = stmt.execute(params![expected.as_deref(), raw])?;
                    c_total += n as u64;
                }
            }

            if a_total + c_total > 0 {
                advance_summaries(&tx, SummaryChange::Metadata)?;
            }
            tx.commit()?;
            (a_total, c_total)
        };

        Ok(NormalizeLensesReport {
            dry_run,
            aliases_configured: aliases.len(),
            assets_updated,
            contents_updated,
            changes,
        })
    }

    /// Populate a fresh temporary benchmark database with `target_files` realistic synthetic
    /// RAW+JPEG records across two storages (Hot NVMe + External Backup NAS) using standard
    /// durable WAL batch transactions (never mutates real photo assets).
    pub fn seed_synthetic_benchmark(&mut self, target_files: usize) -> DbResult<SeedBenchmarkReport> {
        use std::path::PathBuf;
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        if target_files == 0 {
            return Ok(SeedBenchmarkReport::default());
        }

        self.upsert_host("bench-host", "Benchmark Host", "synthetic")?;
        let hot = StorageConfig {
            id: "ssd_hot_bench".into(),
            root: PathBuf::from("/bench/hot"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("bench-nvme".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_backup_bench".into(),
            root: PathBuf::from("/bench/nas"),
            media: MediaType::Hdd,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("bench-nas".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        self.upsert_storage(&hot, "bench-host", StorageStatus::Online)?;
        self.upsert_storage(&nas, "bench-host", StorageStatus::Online)?;
        let run_hot = self.start_scan_run(&hot.id, "benchmark-seed")?;
        let run_nas = self.start_scan_run(&nas.id, "benchmark-seed")?;

        const CAMERAS: [&str; 8] = [
            "Canon EOS R5m2",
            "Canon EOS 7D Mark II",
            "Canon EOS R5",
            "Canon EOS 90D",
            "Canon EOS R7",
            "Canon EOS 6D Mark II",
            "Canon EOS 10D",
            "Canon EOS 20D",
        ];
        const LENSES: [&str; 8] = [
            "RF100-500mm F4.5-7.1 L IS USM",
            "EF100-400mm f/4.5-5.6L IS II USM",
            "RF200-800mm F6.3-9 IS USM",
            "EF24-105mm f/4L IS USM",
            "Unknown 100-400mm",
            "60-600mm F4.5-6.3 DG OS HSM | Sports 018",
            "Unknown 28-75mm",
            "RF24-105mm F4 L IS USM",
        ];

        let now = Utc::now().to_rfc3339();
        let batch_assets = 5_000usize;
        let total_assets = target_files.div_ceil(2);
        let mut files_created = 0u64;
        let mut assets_created = 0u64;
        let mut contents_created = 0u64;

        let mut asset_idx = 0usize;
        while asset_idx < total_assets {
            let chunk_end = (asset_idx + batch_assets).min(total_assets);
            let tx = self.conn.transaction()?;
            {
                let mut ins_asset = tx.prepare_cached(
                    "INSERT INTO assets (
                        public_id, captured_at, camera_make, camera_model,
                        lens_model_raw, lens_model, focal_length_mm, f_number,
                        shutter_speed_s, shutter_speed_str, iso, created_at, updated_at
                     ) VALUES (?1, ?2, 'Canon', ?3, ?4, ?4, ?5, 5.6, 0.0005, '1/2000', ?6, ?7, ?7)",
                )?;
                let mut ins_content = tx.prepare_cached(
                    "INSERT INTO contents (
                        hash_algo, hash_hex, byte_size, media_kind, format, created_at
                     ) VALUES ('blake3', ?1, ?2, ?3, ?4, ?5)",
                )?;
                let mut ins_meta = tx.prepare_cached(
                    "INSERT INTO content_metadata (
                        content_id, extractor, captured_at, camera_make, camera_model,
                        lens_model_raw, lens_model, focal_length_mm, f_number,
                        shutter_speed_s, shutter_speed_str, iso, extracted_at
                     ) VALUES (?1, 'synthetic', ?2, 'Canon', ?3, ?4, ?4, ?5, 5.6, 0.0005, '1/2000', ?6, ?7)",
                )?;
                let mut ins_file = tx.prepare_cached(
                    "INSERT INTO files (
                        storage_id, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, content_id, asset_id, role,
                        presence, last_seen_scan_id, last_seen_at, last_verified_at,
                        created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11, ?12, ?12, ?12, ?12)",
                )?;

                for i in asset_idx..chunk_end {
                    let year = 2003 + (i % 24);
                    let month = 1 + ((i / 24) % 12);
                    let day = 1 + ((i / 288) % 28);
                    let sec_of_day = (i * 17) % 86_400;
                    let hour = sec_of_day / 3600;
                    let minute = (sec_of_day % 3600) / 60;
                    let second = sec_of_day % 60;
                    let captured_at = format!(
                        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
                    );
                    let cam = CAMERAS[i % CAMERAS.len()];
                    let lens = LENSES[(i / 3) % LENSES.len()];
                    let focal = 100.0 + ((i % 7) as f64) * 100.0;
                    let iso = 100i64 * (1 << (i % 6));
                    let public_id = Uuid::now_v7().to_string();

                    ins_asset.execute(params![public_id, captured_at, cam, lens, focal, iso, now])?;
                    let asset_id = tx.last_insert_rowid();
                    assets_created += 1;

                    let (storage_id, role, scan_id) = if i % 2 == 0 {
                        (hot.id.as_str(), "original", run_hot)
                    } else {
                        (nas.id.as_str(), "backup", run_nas)
                    };

                    // File 1: RAW (cr3 / cr2)
                    if (files_created as usize) < target_files {
                        let (ext, fmt, size) = if year >= 2019 {
                            (".cr3", "cr3", 45_000_000i64)
                        } else {
                            (".cr2", "cr2", 24_000_000i64)
                        };
                        let hash_hex = format!("{i:032x}00000000000000000000000000000001");
                        ins_content.execute(params![hash_hex, size, "raw", fmt, now])?;
                        let content_id = tx.last_insert_rowid();
                        contents_created += 1;
                        ins_meta.execute(params![
                            content_id,
                            captured_at,
                            cam,
                            lens,
                            focal,
                            iso,
                            now
                        ])?;

                        let stem = format!("IMG_{i:06}");
                        let file_name = format!("{stem}{ext}");
                        let rel_path = format!("{year:04}/{year:04}_{month:02}_{day:02}/{file_name}");
                        ins_file.execute(params![
                            storage_id,
                            rel_path,
                            file_name,
                            stem,
                            ext,
                            size,
                            1_700_000_000i64 + i as i64,
                            content_id,
                            asset_id,
                            role,
                            scan_id,
                            now
                        ])?;
                        files_created += 1;
                    }

                    // File 2: Companion JPEG
                    if (files_created as usize) < target_files {
                        let size = 8_500_000i64;
                        let hash_hex = format!("{i:032x}00000000000000000000000000000002");
                        ins_content.execute(params![hash_hex, size, "image", "jpeg", now])?;
                        let content_id = tx.last_insert_rowid();
                        contents_created += 1;
                        ins_meta.execute(params![
                            content_id,
                            captured_at,
                            cam,
                            lens,
                            focal,
                            iso,
                            now
                        ])?;

                        let stem = format!("IMG_{i:06}");
                        let file_name = format!("{stem}.JPG");
                        let rel_path = format!("{year:04}/{year:04}_{month:02}_{day:02}/{file_name}");
                        ins_file.execute(params![
                            storage_id,
                            rel_path,
                            file_name,
                            stem,
                            ".jpg",
                            size,
                            1_700_000_000i64 + i as i64,
                            content_id,
                            asset_id,
                            role,
                            scan_id,
                            now
                        ])?;
                        files_created += 1;
                    }
                }
            }
            bump_catalog_generation_conn(&tx)?;
            tx.commit()?;
            asset_idx = chunk_end;
        }

        Ok(SeedBenchmarkReport {
            files_created,
            assets_created,
            contents_created,
        })
    }

}

#[cfg(any(test, feature = "legacy-benchmarks"))]
fn opt_eq_if_both(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x == y,
        _ => true,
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
    match (normalize_subsec(a.as_deref()), normalize_subsec(b.as_deref())) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}


/// Domains that can change independently. Unknown or mixed mutations still
/// use bump_catalog_generation_conn directly and invalidate everything.
#[cfg(any(test, feature = "legacy-benchmarks"))]
enum SummaryChange {
    Metadata,
    AssetMerge,
    SidecarLink,
    Placement,
    StorageDisplay,
}

/// Keep a single publication fence for old readers and concurrent writers.
/// Never promote an already stale entry, even on consecutive partial changes.
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn advance_summaries(tx: &rusqlite::Transaction<'_>, change: SummaryChange) -> DbResult<()> {
    let next = bump_catalog_generation_conn(tx)?;
    if next <= 1 {
        return Ok(());
    }
    let keep_status = matches!(change, SummaryChange::Metadata | SummaryChange::SidecarLink);
    let keep_coverage = !matches!(change, SummaryChange::Placement);
    let keep_asset_stats = matches!(
        change,
        SummaryChange::Placement | SummaryChange::StorageDisplay | SummaryChange::SidecarLink
    );
    tx.execute(
        "UPDATE summary_cache SET generation = ?1 WHERE generation = ?1 - 1 AND (
             (?2 AND cache_key = 'status') OR (?3 AND cache_key = 'coverage') OR
             (?4 AND (cache_key GLOB 'by_year:*' OR cache_key GLOB 'gear_history:*'
                      OR cache_key GLOB 'focal_dist:*'))
         )",
        params![next, keep_status, keep_coverage, keep_asset_stats],
    )?;
    Ok(())
}

#[cfg(any(test, feature = "legacy-benchmarks"))]
fn bump_catalog_generation_conn(conn: &Connection) -> DbResult<i64> {
    let now = Utc::now().to_rfc3339();
    let res = conn.execute(
        "INSERT INTO catalog_meta (key, value, updated_at)
         VALUES ('catalog_generation', '2', ?1)
         ON CONFLICT(key) DO UPDATE SET
           value = CAST(CAST(value AS INTEGER) + 1 AS TEXT),
           updated_at = excluded.updated_at",
        params![now],
    );
    match res {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.contains("no such table") =>
        {
            return Ok(0);
        }
        Err(e) => return Err(e.into()),
    }
    let next: i64 = conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM catalog_meta WHERE key = 'catalog_generation'",
        [],
        |r| r.get(0),
    )?;
    Ok(next)
}

/// Inspect an existing SQLite file in read-only mode before any connection configuration
/// or migration runs. When no `-wal`/`-shm`/`-journal` sidecars exist, opens with
/// `immutable=1` so even a closed WAL-mode DB is inspected without creating sidecars.
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn preflight_existing_db_for_v10(path: &Path, allow_empty_new: bool) -> DbResult<()> {
    let mut has_sidecar = false;
    for ext in ["-wal", "-shm", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ext);
        if Path::new(&side).try_exists()? {
            has_sidecar = true;
            break;
        }
    }

    let ro_conn = if !has_sidecar {
        if let Some(path_str) = path.to_str() {
            #[cfg(windows)]
            let norm = path_str
                .strip_prefix(r"\\?\")
                .unwrap_or(path_str)
                .replace('\\', "/");
            #[cfg(not(windows))]
            let norm = path_str.to_string();
            let escaped = norm
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23");
            Connection::open_with_flags(
                format!("file:{escaped}?mode=ro&immutable=1"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_URI
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        } else {
            let conn = Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.execute_batch(
                "PRAGMA query_only = ON;
                 PRAGMA busy_timeout = 5000;",
            )?;
            conn
        }
    } else {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn
    };

    validate_schema_for_v10(&ro_conn, allow_empty_new)
}

pub(crate) fn configure_connection(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// Register SQLite `REGEXP` scalar function (`expr REGEXP pattern` -> `regexp(pattern, expr)`),
/// compiling each constant regex once per statement via SQLite auxiliary data.
pub(crate) fn register_regexp_function(conn: &Connection) -> DbResult<()> {
    use rusqlite::functions::FunctionFlags;

    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let re = ctx.get_or_create_aux(0, |vr| -> rusqlite::Result<regex::Regex> {
                let pat = vr.as_str()?;
                regex::RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| {
                        rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid regex '{pat}': {e}"),
                        )))
                    })
            })?;
            let is_match = match ctx.get_raw(1).as_str_or_null()? {
                Some(text) => re.is_match(text),
                None => false,
            };
            Ok(is_match)
        },
    )?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    #[test]
    fn reapply_lens_aliases_supports_dry_run_apply_idempotency_and_revert() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("eagle", "Eagle NAS", "freebsd").unwrap();
        let nas = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from("/home/yoshi/Pictures"),
            media: MediaType::Hdd,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&nas, "eagle", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&nas.id, "incremental").unwrap();

        let items = vec![
            UpsertFileInput {
                storage_id: nas.id.clone(),
                rel_path: "2007/IMG_0001.CR2".into(),
                file_name: "IMG_0001.CR2".into(),
                file_stem: "IMG_0001".into(),
                ext: ".cr2".into(),
                byte_size: 10_000,
                mtime_ns: 100,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr2".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "aaa111".into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    extractor: "exiftool-stay-open".into(),
                    captured_at: Some("2007-05-01T10:00:00".into()),
                    camera_model: Some("Canon EOS 20D".into()),
                    lens_model_raw: Some("Unknown 100-400mm".into()),
                    lens_model: Some("Unknown 100-400mm".into()),
                    ..Default::default()
                }),
            },
            UpsertFileInput {
                storage_id: nas.id.clone(),
                rel_path: "2014/IMG_0002.CR2".into(),
                file_name: "IMG_0002.CR2".into(),
                file_stem: "IMG_0002".into(),
                ext: ".cr2".into(),
                byte_size: 20_000,
                mtime_ns: 200,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: "cr2".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "bbb222".into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2014-06-01T10:00:00".into()),
                    camera_model: Some("Canon EOS 6D".into()),
                    lens_model_raw: Some("15-30mm".into()),
                    lens_model: Some("15-30mm".into()),
                    ..Default::default()
                }),
            },
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        let public_ids_before: Vec<Option<String>> = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .map(|r| r.asset_public_id)
            .collect();

        let mut aliases = HashMap::new();
        aliases.insert(
            "Unknown 100-400mm".to_string(),
            "EF100-400mm f/4.5-5.6L IS USM".to_string(),
        );
        aliases.insert(
            "15-30mm".to_string(),
            "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL".to_string(),
        );

        // 1. Dry-run reports planned changes without mutating DB
        let dry = db.reapply_lens_aliases(&aliases, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.assets_updated, 2);
        assert_eq!(dry.contents_updated, 2);
        assert_eq!(dry.changes.len(), 2);
        assert_eq!(
            db.find(&FindFilter {
                lens: Some("SIGMA 15-30mm".into()),
                ..Default::default()
            })
            .unwrap()
            .len(),
            0
        );

        // 2. Real apply updates both assets and content_metadata while preserving raw & public_id
        db.refresh_standard_summaries().unwrap();
        db.write_summary_cache("gear_history:default", &42).unwrap();
        let applied = db.reapply_lens_aliases(&aliases, false).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_none());
        assert_eq!(db.read_summary_cache::<i64>("gear_history:default").unwrap(), None);
        assert!(!applied.dry_run);
        assert_eq!(applied.assets_updated, 2);
        assert_eq!(applied.contents_updated, 2);

        let public_ids_after: Vec<Option<String>> = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .map(|r| r.asset_public_id)
            .collect();
        assert_eq!(public_ids_before, public_ids_after);

        let sigma_rows = db
            .find(&FindFilter {
                lens: Some("SIGMA 15-30mm".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(sigma_rows.len(), 1);
        assert_eq!(
            sigma_rows[0].lens_model.as_deref(),
            Some("SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL")
        );

        // Verify content_metadata preserves lens_model_raw and updates lens_model
        let (cm_raw, cm_norm): (String, String) = db
            .conn
            .query_row(
                "SELECT lens_model_raw, lens_model FROM content_metadata WHERE lens_model_raw = '15-30mm'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cm_raw, "15-30mm");
        assert_eq!(cm_norm, "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL");

        // 3. Second run with same aliases is a no-op (idempotent)
        let again = db.reapply_lens_aliases(&aliases, false).unwrap();
        assert_eq!(again.assets_updated, 0);
        assert_eq!(again.contents_updated, 0);
        assert!(again.changes.is_empty());

        // 4. Removing an alias reverts lens_model back to lens_model_raw
        aliases.remove("15-30mm");
        let reverted = db.reapply_lens_aliases(&aliases, false).unwrap();
        assert_eq!(reverted.assets_updated, 1);
        assert_eq!(reverted.contents_updated, 1);
        assert_eq!(reverted.changes[0].raw_lens, "15-30mm");
        assert_eq!(
            reverted.changes[0].normalized_lens.as_deref(),
            Some("15-30mm")
        );
    }

    #[test]
    fn storage_heartbeat_preserves_summaries_and_reports_current_observation() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "test", "windows").unwrap();
        let mut st = StorageConfig {
            id: "hot".into(), root: "/hot".into(),
            media: wing_photovault_core::model::MediaType::Nvme,
            tier: wing_photovault_core::model::StorageTier::Hot,
            access_mode: wing_photovault_core::model::AccessMode::Managed,
            backup_mode: wing_photovault_core::model::BackupMode::None,
            volume_id: Some("known".into()), failure_domain: None, backup_domain: None,
            priority: None, io_workers: None, sealed: false, min_free_gb: None, exclude_paths: vec![],
        };
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        db.conn.execute("UPDATE storages SET last_seen_at = 'old'", []).unwrap();
        db.refresh_standard_summaries().unwrap();
        let gen = db.catalog_generation().unwrap();
        st.volume_id = None;
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen);
        let seen = db.status_uncached().unwrap().storages.remove(0).last_seen_at;
        assert_ne!(seen.as_deref(), Some("old"));
        assert_eq!(db.status().unwrap().storages[0].last_seen_at, seen);
        assert_eq!(db.stats().unwrap().by_storage[0].last_seen_at, seen);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        db.upsert_storage(&st, "pc", StorageStatus::Offline).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen + 1);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert_eq!(db.status().unwrap().storages[0].last_seen_at, seen);
        assert_eq!(db.status().unwrap().storages[0].status, "offline");
        db.upsert_storage(&st, "pc", StorageStatus::Offline).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen + 1);
        st.backup_domain = Some("new".into());
        db.upsert_storage(&st, "pc", StorageStatus::Offline).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), gen + 2);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());
    }

    #[test]
    fn partial_refresh_does_not_rewrite_hits_or_revive_stale_entries() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(8).unwrap();
        db.refresh_standard_summaries().unwrap();
        db.conn.execute_batch(
            "UPDATE summary_cache SET computed_at = 'original';
             UPDATE summary_cache SET payload_json = 'invalid' WHERE cache_key = 'stats:default';"
        ).unwrap();
        db.refresh_standard_summaries().unwrap();
        let untouched: i64 = db.conn.query_row(
            "SELECT COUNT(*) FROM summary_cache WHERE computed_at = 'original'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(untouched, 2);
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_some());

        for key in ["by_year:default", "gear_history:default", "focal_dist:default", "custom"] {
            db.write_summary_cache(key, &42).unwrap();
        }
        db.mark_file_presence(1, Presence::Missing).unwrap();
        for key in ["by_year:default", "gear_history:default", "focal_dist:default"] {
            assert_eq!(db.read_summary_cache::<i64>(key).unwrap(), Some(42));
        }
        assert_eq!(db.read_summary_cache::<i64>("custom").unwrap(), None);
        let tx = db.conn.transaction().unwrap();
        advance_summaries(&tx, SummaryChange::Metadata).unwrap();
        tx.commit().unwrap();
        for key in ["status", "coverage", "stats:default", "by_year:default"] {
            assert!(db.read_summary_cache::<serde_json::Value>(key).unwrap().is_none());
        }
    }

    #[test]
    fn presence_and_summary_invalidation_roll_back_together() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(2).unwrap();
        db.refresh_standard_summaries().unwrap();
        let gen = db.catalog_generation().unwrap();
        db.conn.execute_batch(
            "CREATE TEMP TRIGGER fail_generation BEFORE UPDATE ON catalog_meta
             BEGIN SELECT RAISE(ABORT, 'fail generation'); END;"
        ).unwrap();
        assert!(db.mark_file_presence(1, Presence::Missing).is_err());
        assert!(db.mark_unseen_as_missing("ssd_hot_bench", -1).is_err());
        assert_eq!(db.catalog_generation().unwrap(), gen);
        assert_eq!(db.status_uncached().unwrap().total_present_files, 2);
        assert_eq!(db.status().unwrap().total_present_files, 2);
    }

    #[test]
    fn summary_cache_hits_and_invalidates_on_catalog_mutation() {
        use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "host1", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("/hot"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        let r1 = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "a.jpg".into(),
                file_name: "a.jpg".into(),
                file_stem: "a".into(),
                ext: "jpg".into(),
                byte_size: 1000,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h1".into(),
                partial_hash: None,
                metadata: None,
            }],
            r1,
        )
        .unwrap();

        let gen1 = db.catalog_generation().unwrap();
        assert!(gen1 >= 2);
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());

        // Pre-aggregate standard summaries -> cache must hit for status, coverage, stats:default
        db.refresh_standard_summaries().unwrap();
        let cached_status = db.read_summary_cache::<StatusReport>("status").unwrap().unwrap();
        let cached_stats = db.read_summary_cache::<StatsReport>("stats:default").unwrap().unwrap();
        assert_eq!(serde_json::to_value(cached_stats).unwrap(),
            serde_json::to_value(db.stats_filtered_uncached(&StatsFilter::default()).unwrap()).unwrap());
        db.publish_if_current(gen1 - 1, || panic!("stale results must be discarded")).unwrap();
        let failed = db.publish_if_current(gen1, || {
            db.write_summary_cache("partial", &123)?;
            Err(DbError::InvalidInput("simulate interrupted refresh".into()))
        });
        assert!(failed.is_err());
        assert_eq!(db.read_summary_cache::<i64>("partial").unwrap(), None);
        assert_eq!(cached_status.total_present_files, 1);
        assert!(db
            .read_summary_cache::<StorageCoverageReport>("coverage")
            .unwrap()
            .is_some());
        assert!(db
            .read_summary_cache::<StatsReport>("stats:default")
            .unwrap()
            .is_some());

        // Mutate catalog -> generation advances and old cache entries are ignored automatically
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "b.jpg".into(),
                file_name: "b.jpg".into(),
                file_stem: "b".into(),
                ext: "jpg".into(),
                byte_size: 2000,
                mtime_ns: 2,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h2".into(),
                partial_hash: None,
                metadata: None,
            }],
            r1,
        )
        .unwrap();

        let gen2 = db.catalog_generation().unwrap();
        assert!(gen2 > gen1);
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert_eq!(db.status().unwrap().total_present_files, 2);
    }

    #[test]
    fn path_wildcards_and_regex_work_consistently_across_sql_and_rust() {
        // 1. Rust matcher unit assertions: wildcards (*, ?), leading-slash anchor, and regex
        assert!(matches_rel_path_filter(
            "2025/2025_05_04/1M5A4235-強化-NR.dng",
            None,
            Some("/2025/*.dng")
        ));
        assert!(!matches_rel_path_filter(
            "2025/2025_05_04/1M5A4235-強化-NR.dng.xmp",
            None,
            Some("/2025/*.dng")
        ));
        assert!(!matches_rel_path_filter(
            "old/2025/1M5A4235.dng",
            None,
            Some("/2025/*.dng")
        ));
        assert!(matches_rel_path_filter(
            "2011/2011_09_17/_MG_3822.CR2",
            None,
            Some("_MG_382?.cr2")
        ));
        assert!(matches_rel_path_filter(
            "2025/2025_05_04/1M5A4235.CR3",
            None,
            Some("/2025/*/")
        ));

        let re_ci = compile_path_regex(r"^2025/.*-強化-.*\.dng$").unwrap();
        assert!(matches_rel_path_filter_with_regex(
            "2025/2025_05_04/1M5A4235-強化-NR.DNG",
            None,
            None,
            Some(&re_ci)
        ));
        let re_cs = compile_path_regex(r"(?-i)\.CR3$").unwrap();
        assert!(matches_rel_path_filter_with_regex(
            "2025/2025_05_04/1M5A4235.CR3",
            None,
            None,
            Some(&re_cs)
        ));
        assert!(!matches_rel_path_filter_with_regex(
            "2025/2025_05_04/1M5A4235.cr3",
            None,
            None,
            Some(&re_cs)
        ));
        assert!(compile_path_regex("[unclosed").is_err());

        // 2. SQLite `find` with wildcard `--path` and `--path-regex` (REGEXP scalar function)
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("I:/Pictures"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-1".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&st, "h1", StorageStatus::Online).unwrap();

        let samples = [
            ("2025/2025_05_04/1M5A4235.CR3", "1M5A4235", ".cr3", "cr3", "h1"),
            ("2025/2025_05_04/1M5A4235-強化-NR.dng", "1M5A4235-強化-NR", ".dng", "dng", "h2"),
            ("2011/2011_09_17/_MG_3822.CR2", "_MG_3822", ".cr2", "cr2", "h3"),
            ("2011/2011_09_17/_MG_3823.cr2", "_MG_3823", ".cr2", "cr2", "h4"),
        ];
        let batch: Vec<UpsertFileInput> = samples
            .into_iter()
            .map(|(rel, stem, ext, fmt, hash)| UpsertFileInput {
                storage_id: "ssd_hot".to_string(),
                rel_path: rel.to_string(),
                file_name: rel.rsplit('/').next().unwrap().to_string(),
                file_stem: stem.to_string(),
                ext: ext.to_string(),
                byte_size: 1000,
                mtime_ns: 1_700_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: fmt.to_string(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.to_string(),
                partial_hash: None,
                metadata: None,
            })
            .collect();
        let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(&batch, run_id).unwrap();

        let wc = db
            .find(&FindFilter {
                path_contains: Some("/2025/*.dng".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(wc.len(), 1);
        assert_eq!(wc[0].rel_path, "2025/2025_05_04/1M5A4235-強化-NR.dng");

        let qmark = db
            .find(&FindFilter {
                path_contains: Some("_MG_382?.CR2".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(qmark.len(), 2);

        let rx_ci = db
            .find(&FindFilter {
                path_regex: Some(r"_MG_382[23]\.cr2$".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rx_ci.len(), 2);

        let rx_cs = db
            .find(&FindFilter {
                path_regex: Some(r"(?-i)_MG_382[23]\.CR2$".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rx_cs.len(), 1);
        assert_eq!(rx_cs[0].rel_path, "2011/2011_09_17/_MG_3822.CR2");

        // Invalid regex must fail closed
        assert!(db
            .find(&FindFilter {
                path_regex: Some("[invalid".into()),
                ..Default::default()
            })
            .is_err());
    }
}
