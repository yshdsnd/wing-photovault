use std::fmt;

use super::*;

/// Known `operation_journal.op_type` values written by WING PhotoVault.
///
/// Stored as lowercase snake_case strings in SQLite to preserve existing DB and JSON contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalOpType {
    Backup,
    BackupRestore,
    Ingest,
    Move,
    ArchiveEvict,
    Copy,
    Verify,
    Quarantine,
    Restore,
    TrashPut,
    TrashRestore,
    TrashDelete,
    QuarantineToTrash,
    TrashToQuarantine,
    ResolveConflict,
    ConflictQuarantine,
    ConflictTrash,
    UnlinkDerivative,
}

impl JournalOpType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::BackupRestore => "backup_restore",
            Self::Ingest => "ingest",
            Self::Move => "move",
            Self::ArchiveEvict => "archive_evict",
            Self::Copy => "copy",
            Self::Verify => "verify",
            Self::Quarantine => "quarantine",
            Self::Restore => "restore",
            Self::TrashPut => "trash_put",
            Self::TrashRestore => "trash_restore",
            Self::TrashDelete => "trash_delete",
            Self::QuarantineToTrash => "quarantine_to_trash",
            Self::TrashToQuarantine => "trash_to_quarantine",
            Self::ResolveConflict => "resolve_conflict",
            Self::ConflictQuarantine => "conflict_quarantine",
            Self::ConflictTrash => "conflict_trash",
            Self::UnlinkDerivative => "unlink_derivative",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "backup" => Some(Self::Backup),
            "backup_restore" => Some(Self::BackupRestore),
            "ingest" => Some(Self::Ingest),
            "move" => Some(Self::Move),
            "archive_evict" => Some(Self::ArchiveEvict),
            "copy" => Some(Self::Copy),
            "verify" => Some(Self::Verify),
            "quarantine" => Some(Self::Quarantine),
            "restore" => Some(Self::Restore),
            "trash_put" => Some(Self::TrashPut),
            "trash_restore" => Some(Self::TrashRestore),
            "trash_delete" => Some(Self::TrashDelete),
            "quarantine_to_trash" => Some(Self::QuarantineToTrash),
            "trash_to_quarantine" => Some(Self::TrashToQuarantine),
            "resolve_conflict" => Some(Self::ResolveConflict),
            "conflict_quarantine" => Some(Self::ConflictQuarantine),
            "conflict_trash" => Some(Self::ConflictTrash),
            "unlink_derivative" => Some(Self::UnlinkDerivative),
            _ => None,
        }
    }
}

impl fmt::Display for JournalOpType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Known `operation_journal.state` values written by WING PhotoVault.
///
/// Stored as lowercase snake_case strings in SQLite to preserve existing DB and JSON contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    Planned,
    Copied,
    Verified,
    Committed,
    Failed,
    RolledBack,
    Resolved,
    Ignored,
}

impl JournalState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Copied => "copied",
            Self::Verified => "verified",
            Self::Committed => "committed",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
            Self::Resolved => "resolved",
            Self::Ignored => "ignored",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "planned" => Some(Self::Planned),
            "copied" => Some(Self::Copied),
            "verified" => Some(Self::Verified),
            "committed" => Some(Self::Committed),
            "failed" => Some(Self::Failed),
            "rolled_back" => Some(Self::RolledBack),
            "resolved" => Some(Self::Resolved),
            "ignored" => Some(Self::Ignored),
            _ => None,
        }
    }

    /// Returns true for terminal states excluded by `JournalFilter::incomplete_only`.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Committed | Self::Failed | Self::RolledBack | Self::Resolved | Self::Ignored
        )
    }
}

impl fmt::Display for JournalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct JournalEntryInput {
    pub op_group_id: String,
    pub op_type: JournalOpType,
    pub state: JournalState,
    pub host_id: Option<String>,
    pub asset_id: Option<i64>,
    pub file_id: Option<i64>,
    pub src_storage_id: Option<String>,
    pub src_rel_path: Option<String>,
    pub dst_storage_id: Option<String>,
    pub dst_rel_path: Option<String>,
    pub expected_algo: Option<String>,
    pub expected_hash: Option<String>,
    pub actual_hash: Option<String>,
    pub byte_size: Option<i64>,
    pub error_message: Option<String>,
}

/// Row read from `operation_journal`.
///
/// Read-side unknown-value policy: `op_type` and `state` are preserved as raw `String`s so
/// legacy or future values in existing SQLite catalogs never fail deserialization and the JSON
/// contract remains unchanged. Callers that need typed matching can use `op_type_enum()` /
/// `state_enum()`.
#[derive(Debug, Clone, Serialize)]
pub struct JournalRow {
    pub id: i64,
    pub op_group_id: String,
    pub op_type: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dst_storage_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dst_rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_algo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl JournalRow {
    /// Parse `op_type` into a known [`JournalOpType`], returning `None` for unknown values.
    pub fn op_type_enum(&self) -> Option<JournalOpType> {
        JournalOpType::parse_str(&self.op_type)
    }

    /// Parse `state` into a known [`JournalState`], returning `None` for unknown values.
    pub fn state_enum(&self) -> Option<JournalState> {
        JournalState::parse_str(&self.state)
    }
}

#[derive(Debug, Clone, Default)]
pub struct JournalFilter {
    pub op_type: Option<String>,
    pub state: Option<String>,
    pub incomplete_only: bool,
    pub limit: Option<usize>,
}


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
    pub fn insert_journal_entry(&self, input: &JournalEntryInput) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO operation_journal (
                op_group_id, op_type, state, host_id, asset_id, file_id,
                src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                expected_algo, expected_hash, actual_hash, byte_size, error_message,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
            params![
                input.op_group_id,
                input.op_type.as_str(),
                input.state.as_str(),
                input.host_id,
                input.asset_id,
                input.file_id,
                input.src_storage_id,
                input.src_rel_path,
                input.dst_storage_id,
                input.dst_rel_path,
                input.expected_algo,
                input.expected_hash,
                input.actual_hash,
                input.byte_size,
                input.error_message,
                now,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn insert_journal_entries_batch(&mut self, inputs: &[JournalEntryInput]) -> DbResult<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO operation_journal (
                    op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
            )?;
            let mut resolve_stmt = tx.prepare_cached(
                "UPDATE operation_journal
                 SET state = 'resolved',
                     error_message = CASE
                         WHEN error_message IS NULL OR error_message = '' THEN 'resolved by subsequent committed copy'
                         ELSE error_message || ' | resolved by subsequent committed copy'
                     END,
                     updated_at = ?1
                 WHERE state = 'failed'
                   AND dst_storage_id = ?2
                   AND dst_rel_path = ?3",
            )?;
            for input in inputs {
                stmt.execute(params![
                    input.op_group_id,
                    input.op_type.as_str(),
                    input.state.as_str(),
                    input.host_id,
                    input.asset_id,
                    input.file_id,
                    input.src_storage_id,
                    input.src_rel_path,
                    input.dst_storage_id,
                    input.dst_rel_path,
                    input.expected_algo,
                    input.expected_hash,
                    input.actual_hash,
                    input.byte_size,
                    input.error_message,
                    now,
                ])?;
                if input.state == JournalState::Committed {
                    if let (Some(dst_st), Some(dst_rel)) =
                        (input.dst_storage_id.as_deref(), input.dst_rel_path.as_deref())
                    {
                        resolve_stmt.execute(params![now, dst_st, dst_rel])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_journal_state(
        &self,
        id: i64,
        state: JournalState,
        actual_hash: Option<&str>,
        error_message: Option<&str>,
    ) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE operation_journal
             SET state = ?1,
                 actual_hash = COALESCE(?2, actual_hash),
                 error_message = COALESCE(?3, error_message),
                 updated_at = ?4
             WHERE id = ?5",
            params![state.as_str(), actual_hash, error_message, now, id],
        )?;
        Ok(())
    }

    pub fn list_journal_entries(&self, filter: &JournalFilter) -> DbResult<Vec<JournalRow>> {
        let mut sql = String::from(
            "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
             FROM operation_journal
             WHERE 1=1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(op) = &filter.op_type {
            sql.push_str(" AND LOWER(op_type) = LOWER(?)");
            binds.push(op.clone().into());
        }
        if let Some(st) = &filter.state {
            sql.push_str(" AND LOWER(state) = LOWER(?)");
            binds.push(st.clone().into());
        }
        if filter.incomplete_only {
            sql.push_str(
                " AND state NOT IN ('committed', 'failed', 'rolled_back', 'resolved', 'ignored')",
            );
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(limit) = filter.limit {
            if limit > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((limit as i64).into());
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok(JournalRow {
                id: r.get(0)?,
                op_group_id: r.get(1)?,
                op_type: r.get(2)?,
                state: r.get(3)?,
                host_id: r.get(4)?,
                asset_id: r.get(5)?,
                file_id: r.get(6)?,
                src_storage_id: r.get(7)?,
                src_rel_path: r.get(8)?,
                dst_storage_id: r.get(9)?,
                dst_rel_path: r.get(10)?,
                expected_algo: r.get(11)?,
                expected_hash: r.get(12)?,
                actual_hash: r.get(13)?,
                byte_size: r.get(14)?,
                error_message: r.get(15)?,
                created_at: r.get(16)?,
                updated_at: r.get(17)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }


    /// Check whether a `present` catalog entry already exists at `(storage_id, rel_path)`
    /// (and, when `expected_hash` is provided, matches that content hash).
    /// Used by `wingpv recover` to detect incomplete journal rows superseded by a later run.
    pub fn list_failed_journal_ids_by_group(&self, op_group_id: &str) -> DbResult<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM operation_journal
             WHERE state = 'failed' AND op_group_id = ?1
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![op_group_id], |r| r.get::<_, i64>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        Ok(ids)
    }

    pub fn get_journal_entry(&self, id: i64) -> DbResult<Option<JournalRow>> {
        self.conn
            .query_row(
                "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                        src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                        expected_algo, expected_hash, actual_hash, byte_size, error_message,
                        created_at, updated_at
                 FROM operation_journal
                 WHERE id = ?1",
                params![id],
                |r| {
                    Ok(JournalRow {
                        id: r.get(0)?,
                        op_group_id: r.get(1)?,
                        op_type: r.get(2)?,
                        state: r.get(3)?,
                        host_id: r.get(4)?,
                        asset_id: r.get(5)?,
                        file_id: r.get(6)?,
                        src_storage_id: r.get(7)?,
                        src_rel_path: r.get(8)?,
                        dst_storage_id: r.get(9)?,
                        dst_rel_path: r.get(10)?,
                        expected_algo: r.get(11)?,
                        expected_hash: r.get(12)?,
                        actual_hash: r.get(13)?,
                        byte_size: r.get(14)?,
                        error_message: r.get(15)?,
                        created_at: r.get(16)?,
                        updated_at: r.get(17)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Check whether a content hash is already present anywhere on `storage_id` (even under a different path).
    pub fn has_present_content_hash_on_storage(
        &self,
        storage_id: &str,
        hash_hex: &str,
    ) -> DbResult<bool> {
        // Drive from `contents(hash_algo, hash_hex)` unique index into the covering index
        // `idx_files_presence_content_storage(presence, content_id, storage_id)` to avoid
        // scanning all files on `storage_id` per journal entry.
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1
                 FROM contents c
                 CROSS JOIN files f
                 WHERE c.hash_algo IN ('blake3', 'sha256')
                   AND c.hash_hex = ?2
                   AND f.presence = 'present'
                   AND f.content_id = c.id
                   AND f.storage_id = ?1
                 LIMIT 1",
                params![storage_id, hash_hex],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// Batch-update multiple `operation_journal` entries inside a single SQLite transaction.
    pub fn batch_update_journal_states(
        &mut self,
        updates: &[(i64, JournalState, Option<&str>, Option<&str>)],
    ) -> DbResult<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut changed = 0usize;
        {
            let mut stmt = tx.prepare(
                "UPDATE operation_journal
                 SET state = ?1,
                     actual_hash = COALESCE(?2, actual_hash),
                     error_message = COALESCE(?3, error_message),
                     updated_at = ?4
                 WHERE id = ?5",
            )?;
            for (id, state, actual_hash, error_message) in updates {
                changed += stmt.execute(params![state.as_str(), actual_hash, error_message, now, id])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    #[test]
    fn operation_journal_lifecycle_and_verify_candidates_work() {
        let mut db = Database::open_in_memory().unwrap();
        assert_eq!(db.status().unwrap().schema_version, 10);

        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_bak".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "h1", StorageStatus::Online).unwrap();
        let run_h = db.start_scan_run("ssd_hot", "full").unwrap();
        let run_n = db.start_scan_run("nas_bak", "full").unwrap();

        let mk = |sid: &str, rel: &str, hash: &str, role: FileRole| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: "IMG_1".into(),
            ext: ".jpg".into(),
            byte_size: 1024,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };
        db.upsert_scanned_batch(
            &[
                mk("ssd_hot", "2026/IMG_1.JPG", "hash_ok", FileRole::Original),
                mk("ssd_hot", "2026/IMG_2.JPG", "hash_rot", FileRole::Original),
            ],
            run_h,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk("nas_bak", "2026/IMG_2.JPG", "hash_rot", FileRole::Backup)],
            run_n,
        )
        .unwrap();

        // Candidates return both files on ssd_hot
        let cands = db.select_verify_candidates("ssd_hot", None, None).unwrap();
        assert_eq!(cands.len(), 2);

        // Mark IMG_1 verified OK -> older_than future cutoff excludes it, keeping IMG_2 if unverified
        db.record_verify_ok_batch(&[cands[0].file_id]).unwrap();
        let remaining = db
            .select_verify_candidates("ssd_hot", Some("2000-01-01T00:00:00Z"), None)
            .unwrap();
        assert_eq!(remaining.len(), 0); // both have last_verified_at set on scan or verify

        // Mark IMG_2 corrupted & check healthy backup copy on nas_bak
        let rot = cands.iter().find(|c| c.rel_path == "2026/IMG_2.JPG").unwrap();
        db.mark_file_presence(rot.file_id, Presence::Corrupted)
            .unwrap();
        let copies = db
            .find_healthy_copies_elsewhere(rot.content_id, rot.file_id)
            .unwrap();
        assert_eq!(copies, vec!["nas_bak:2026/IMG_2.JPG".to_string()]);

        // Journal lifecycle: insert planned -> transition to committed; insert incomplete & failed
        let j1 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "grp-1".into(),
                op_type: JournalOpType::Copy,
                state: JournalState::Planned,
                host_id: Some("h1".into()),
                asset_id: rot.asset_id,
                file_id: Some(rot.file_id),
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/IMG_2.JPG".into()),
                dst_storage_id: None,
                dst_rel_path: Some("out/IMG_2.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("hash_rot".into()),
                actual_hash: None,
                byte_size: Some(1024),
                error_message: None,
            })
            .unwrap();
        db.update_journal_state(j1, JournalState::Committed, Some("hash_rot"), None)
            .unwrap();

        let _j2 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "grp-2".into(),
                op_type: JournalOpType::Verify,
                state: JournalState::Failed,
                host_id: Some("h1".into()),
                asset_id: rot.asset_id,
                file_id: Some(rot.file_id),
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/IMG_2.JPG".into()),
                dst_storage_id: None,
                dst_rel_path: None,
                expected_algo: Some("blake3".into()),
                expected_hash: Some("hash_rot".into()),
                actual_hash: Some("hash_corrupted".into()),
                byte_size: Some(1024),
                error_message: Some("silent bit-rot detected".into()),
            })
            .unwrap();

        let _j3 = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "grp-3".into(),
                op_type: JournalOpType::Quarantine,
                state: JournalState::Copied,
                host_id: Some("h1".into()),
                asset_id: None,
                file_id: None,
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some("2026/IMG_1.JPG".into()),
                dst_storage_id: None,
                dst_rel_path: Some("quarantine/IMG_1.JPG".into()),
                expected_algo: Some("blake3".into()),
                expected_hash: Some("hash_ok".into()),
                actual_hash: None,
                byte_size: Some(1024),
                error_message: None,
            })
            .unwrap();

        let all = db.list_journal_entries(&JournalFilter::default()).unwrap();
        assert_eq!(all.len(), 3);
        let inc = db
            .list_journal_entries(&JournalFilter {
                incomplete_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(inc.len(), 1);
        assert_eq!(inc[0].op_type, "quarantine");
        assert_eq!(inc[0].state, "copied");

        // Quarantine & restore DB lifecycle preserves Asset ID
        let orig_aid = cands[0].asset_id;
        let qid = db
            .commit_quarantine_record(&QuarantineRecordInput {
                file_id: cands[0].file_id,
                asset_id: orig_aid,
                content_id: cands[0].content_id,
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: cands[0].rel_path.clone(),
                orig_role: "original".into(),
                quarantine_path: r"Q:\ssd_hot\2026\IMG_1.JPG".into(),
                hash_algo: "blake3".into(),
                hash_hex: "hash_ok".into(),
                byte_size: 1024,
                reason: "duplicate".into(),
            })
            .unwrap();
        assert_eq!(db.list_quarantine_records(true, None).unwrap().len(), 1);
        // File is no longer present while quarantined
        assert!(!db
            .find(&FindFilter::default())
            .unwrap()
            .iter()
            .any(|f| f.file_id == cands[0].file_id));

        // Restore brings file back as present with identical Asset ID
        db.commit_quarantine_restore(qid).unwrap();
        assert_eq!(db.list_quarantine_records(true, None).unwrap().len(), 0);
        let restored = db
            .find(&FindFilter::default())
            .unwrap()
            .into_iter()
            .find(|f| f.file_id == cands[0].file_id)
            .unwrap();
        assert_eq!(restored.asset_id, orig_aid);
        assert_eq!(restored.role, "original");
    }

    #[test]
    fn journal_types_roundtrip_and_preserve_unknown_read_values() {
        let all_ops = [
            JournalOpType::Backup,
            JournalOpType::BackupRestore,
            JournalOpType::Ingest,
            JournalOpType::Move,
            JournalOpType::ArchiveEvict,
            JournalOpType::Copy,
            JournalOpType::Verify,
            JournalOpType::Quarantine,
            JournalOpType::Restore,
            JournalOpType::TrashPut,
            JournalOpType::TrashRestore,
            JournalOpType::TrashDelete,
            JournalOpType::QuarantineToTrash,
            JournalOpType::TrashToQuarantine,
            JournalOpType::ResolveConflict,
            JournalOpType::ConflictQuarantine,
            JournalOpType::ConflictTrash,
            JournalOpType::UnlinkDerivative,
        ];
        for op in all_ops {
            assert_eq!(JournalOpType::parse_str(op.as_str()), Some(op));
            assert_eq!(
                JournalOpType::parse_str(&op.as_str().to_ascii_uppercase()),
                Some(op)
            );
            assert_eq!(op.to_string(), op.as_str());
        }
        assert_eq!(JournalOpType::parse_str("future_op"), None);

        let all_states = [
            (JournalState::Planned, false),
            (JournalState::Copied, false),
            (JournalState::Verified, false),
            (JournalState::Committed, true),
            (JournalState::Failed, true),
            (JournalState::RolledBack, true),
            (JournalState::Resolved, true),
            (JournalState::Ignored, true),
        ];
        for (st, terminal) in all_states {
            assert_eq!(JournalState::parse_str(st.as_str()), Some(st));
            assert_eq!(st.is_terminal(), terminal);
            assert_eq!(st.to_string(), st.as_str());
        }
        assert_eq!(JournalState::parse_str("future_state"), None);

        // Unknown values already present in SQLite must be read without error and preserved verbatim.
        let db = Database::open_in_memory().unwrap();
        db.conn
            .execute(
                "INSERT INTO operation_journal (op_group_id, op_type, state, created_at, updated_at)
                 VALUES ('grp-legacy', 'legacy_custom_op', 'legacy_custom_state', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let rows = db.list_journal_entries(&JournalFilter::default()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].op_type, "legacy_custom_op");
        assert_eq!(rows[0].state, "legacy_custom_state");
        assert_eq!(rows[0].op_type_enum(), None);
        assert_eq!(rows[0].state_enum(), None);
    }
}
