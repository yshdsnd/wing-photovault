use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, Transaction};

use crate::database::Database;
use crate::error::DbResult;
use crate::model::{JournalOpType, JournalRow};
use crate::repo::retention::{
    ensure_path_not_reserved_by_retained, ensure_physical_path_not_aliased_to_retained,
};
use crate::repo::storage::IdentityRequirement;

use super::observe::observe_entry_endpoints;
use super::plan::plan_entry_recovery;
use super::{EntityObservation, PlannedDecision, RecoverAction};
pub(super) enum EntryPrecondition {
    Ready,
    StateChanged(String),
    RowModified(String),
    ReferenceMismatch(String),
}

pub(super) fn check_entry_still_consistent_in_tx(
    tx: &Transaction<'_>,
    expected: &JournalRow,
) -> DbResult<EntryPrecondition> {
    let journal_id = expected.id;
    #[allow(clippy::type_complexity)]
    let cur: Option<(
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    )> = tx
        .query_row(
            "SELECT op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message
             FROM journal_history WHERE id = ?1",
            params![journal_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                ))
            },
        )
        .optional()?;
    let Some((
        cur_op_group_id,
        cur_op_type,
        cur_state,
        cur_host_id,
        cur_asset_id,
        cur_file_id,
        cur_src_storage_id,
        cur_src_rel_path,
        cur_dst_storage_id,
        cur_dst_rel_path,
        cur_expected_algo,
        cur_expected_hash,
        cur_actual_hash,
        cur_byte_size,
        cur_error_message,
    )) = cur
    else {
        return Ok(EntryPrecondition::StateChanged("missing".to_string()));
    };
    if cur_state != expected.state {
        return Ok(EntryPrecondition::StateChanged(cur_state));
    }
    if cur_op_group_id != expected.op_group_id
        || cur_op_type != expected.op_type
        || cur_host_id != expected.host_id
        || cur_asset_id != expected.asset_id
        || cur_file_id != expected.file_id
        || cur_src_storage_id != expected.src_storage_id
        || cur_src_rel_path != expected.src_rel_path
        || cur_dst_storage_id != expected.dst_storage_id
        || cur_dst_rel_path != expected.dst_rel_path
        || cur_expected_algo != expected.expected_algo
        || cur_expected_hash != expected.expected_hash
        || cur_actual_hash != expected.actual_hash
        || cur_byte_size != expected.byte_size
        || cur_error_message != expected.error_message
    {
        return Ok(EntryPrecondition::RowModified(cur_state));
    }

    #[allow(clippy::type_complexity)]
    let paired: Option<(
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    )> = tx
        .query_row(
            "SELECT h.host_id, p.host_id,
                    h.asset_id, p.asset_id,
                    h.file_id, p.file_id,
                    h.src_storage_id, sc_src.storage_key, p.src_key,
                    h.dst_storage_id, sc_dst.storage_key, p.dst_key
             FROM journal_history h
             JOIN journal_pending p ON p.id = h.id
             LEFT JOIN storage_config sc_src ON sc_src.id = h.src_storage_id
             LEFT JOIN storage_config sc_dst ON sc_dst.id = h.dst_storage_id
             WHERE h.id = ?1",
            params![journal_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            },
        )
        .optional()?;

    let Some((
        h_host,
        p_host,
        h_asset,
        p_asset,
        h_file,
        p_file,
        h_src_id,
        h_src_key,
        p_src_key,
        h_dst_id,
        h_dst_key,
        p_dst_key,
    )) = paired
    else {
        return Ok(EntryPrecondition::ReferenceMismatch(
            "journal_pending row disappeared before terminal transition; holding".to_string(),
        ));
    };

    if h_host != p_host
        || h_asset != p_asset
        || h_file != p_file
        || h_src_id.is_some() != p_src_key.is_some()
        || h_src_key != p_src_key
        || h_dst_id.is_some() != p_dst_key.is_some()
        || h_dst_key != p_dst_key
    {
        return Ok(EntryPrecondition::ReferenceMismatch(
            "journal_history/journal_pending reference mismatch detected right before commit; preserving both rows and holding".to_string(),
        ));
    }

    Ok(EntryPrecondition::Ready)
}

fn check_dst_not_reserved_or_aliased_in_tx(
    conn: &rusqlite::Connection,
    dst_sk: i64,
    dst_st: &str,
    dst_root: Option<&Path>,
    dst_rel: &str,
) -> Option<String> {
    if let Err(e) = ensure_path_not_reserved_by_retained(conn, dst_sk, dst_st, dst_rel) {
        return Some(format!(
            "destination '{dst_st}:{dst_rel}' is reserved by an active retained entry: {e}"
        ));
    }
    if let Some(root) = dst_root {
        let target_path = root.join(dst_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Err(e) = ensure_physical_path_not_aliased_to_retained(
            conn,
            dst_sk,
            dst_st,
            root,
            &target_path,
        ) {
            return Some(format!(
                "destination '{dst_st}:{dst_rel}' is physically aliased to an active retained entry: {e}"
            ));
        }
    }
    None
}

pub(super) struct MoveCommitPlan {
    pub(super) dst_sk: i64,
    pub(super) file_id: i64,
    pub(super) src_aid: Option<i64>,
    pub(super) existing_dst_fid: Option<i64>,
}

/// Read-only precondition check shared between `dry_run` preview and the `IMMEDIATE` tx
/// commit in `apply_finalize_move_commit`.
pub(super) fn check_move_commit_preconditions(
    conn: &rusqlite::Connection,
    row: &JournalRow,
    dst_root: Option<&Path>,
) -> DbResult<Result<MoveCommitPlan, String>> {
    let (
        Some(src_st),
        Some(src_rel),
        Some(dst_st),
        Some(dst_rel),
        Some(file_id),
        Some(exp_algo),
        Some(exp_hash),
    ) = (
        row.src_storage_id.as_deref(),
        row.src_rel_path.as_deref(),
        row.dst_storage_id.as_deref(),
        row.dst_rel_path.as_deref(),
        row.file_id,
        row.expected_algo.as_deref(),
        row.expected_hash.as_deref(),
    )
    else {
        return Ok(Err(
            "missing source/destination/hash metadata or file_id for move finalization".to_string(),
        ));
    };

    let Some(dst_sk) = crate::repo::storage::lookup_storage_key(conn, dst_st).optional()? else {
        return Ok(Err(format!(
            "destination storage '{dst_st}' not found in storage_config"
        )));
    };

    #[allow(clippy::type_complexity)]
    let src_file: Option<(
        Option<i64>,
        Option<i64>,
        String,
        String,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT f.content_id, f.asset_id, sc.id, f.rel_path, c.hash_algo, c.hash_hex
             FROM files f
             JOIN storage_config sc ON sc.storage_key = f.storage_key
             LEFT JOIN contents c ON c.id = f.content_id
             WHERE f.id = ?1",
            params![file_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((Some(src_cid), src_aid, cur_src_st, cur_src_rel, cur_algo, cur_hash)) = src_file
    else {
        return Ok(Err(format!(
            "source file #{file_id} missing or has NULL content_id"
        )));
    };
    if cur_src_st != src_st
        || cur_src_rel != src_rel
        || src_aid != row.asset_id
        || !cur_algo
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(exp_algo))
        || cur_hash.as_deref() != Some(exp_hash)
    {
        return Ok(Err(format!(
            "source file #{file_id} catalog row no longer matches journal entry (storage/path/asset_id/content hash changed); holding"
        )));
    }

    if let Some(reason) =
        check_dst_not_reserved_or_aliased_in_tx(conn, dst_sk, dst_st, dst_root, dst_rel)
    {
        return Ok(Err(reason));
    }

    let existing_dst: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT id, content_id FROM files WHERE storage_key = ?1 AND rel_path = ?2 AND id != ?3",
            params![dst_sk, dst_rel, file_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let existing_dst_fid = match existing_dst {
        Some((dst_fid, Some(other_cid))) if other_cid != src_cid => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) references differing content_id {other_cid} (expected {src_cid})"
            )));
        }
        Some((dst_fid, None)) => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) has NULL content_id; holding"
            )));
        }
        Some((dst_fid, Some(_))) => Some(dst_fid),
        None => None,
    };

    Ok(Ok(MoveCommitPlan {
        dst_sk,
        file_id,
        src_aid,
        existing_dst_fid,
    }))
}

pub(super) struct CopyCommitPlan {
    pub(super) dst_sk: i64,
    pub(super) content_id: i64,
    pub(super) asset_id: Option<i64>,
    pub(super) target_role: &'static str,
    pub(super) existing_dst_fid: Option<i64>,
}

/// Read-only precondition check shared between `dry_run` preview and the `IMMEDIATE` tx
/// commit in `apply_finalize_copy_commit`.
pub(super) fn check_copy_commit_preconditions(
    conn: &rusqlite::Connection,
    row: &JournalRow,
    observed_hash: &str,
    dst_root: Option<&Path>,
) -> DbResult<Result<CopyCommitPlan, String>> {
    let (Some(dst_st), Some(dst_rel), Some(algo)) = (
        row.dst_storage_id.as_deref(),
        row.dst_rel_path.as_deref(),
        row.expected_algo.as_deref(),
    ) else {
        return Ok(Err(
            "missing destination metadata for copy finalization".to_string(),
        ));
    };

    let Some(dst_sk) = crate::repo::storage::lookup_storage_key(conn, dst_st).optional()? else {
        return Ok(Err(format!(
            "destination storage '{dst_st}' not found in storage_config"
        )));
    };

    let Some(content_id): Option<i64> = conn
        .query_row(
            "SELECT id FROM contents WHERE LOWER(hash_algo) = LOWER(?1) AND hash_hex = ?2",
            params![algo, observed_hash],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(Err(format!(
            "matching content row ({algo}:{observed_hash}) does not exist yet; holding for explicit re-scan/review"
        )));
    };

    if let Some(reason) =
        check_dst_not_reserved_or_aliased_in_tx(conn, dst_sk, dst_st, dst_root, dst_rel)
    {
        return Ok(Err(reason));
    }

    let target_role = if JournalOpType::parse_str(&row.op_type) == Some(JournalOpType::Backup) {
        "backup"
    } else {
        "original"
    };
    let asset_id: Option<i64> = conn
        .query_row(
            "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
            params![content_id],
            |r| r.get(0),
        )
        .optional()?
        .or(row.asset_id);

    let existing_dst: Option<(i64, Option<i64>)> = conn
        .query_row(
            "SELECT id, content_id FROM files WHERE storage_key = ?1 AND rel_path = ?2",
            params![dst_sk, dst_rel],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let existing_dst_fid = match existing_dst {
        Some((dst_fid, Some(other_cid))) if other_cid != content_id => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) references differing content_id {other_cid}"
            )));
        }
        Some((dst_fid, None)) => {
            return Ok(Err(format!(
                "destination '{dst_st}:{dst_rel}' (file #{dst_fid}) has NULL content_id; holding"
            )));
        }
        Some((dst_fid, Some(_))) => Some(dst_fid),
        None => None,
    };

    Ok(Ok(CopyCommitPlan {
        dst_sk,
        content_id,
        asset_id,
        target_role,
        existing_dst_fid,
    }))
}

pub(super) struct VerifiedLockedCommit {
    pub(super) dst_root: Option<PathBuf>,
    pub(super) observed_hash: String,
    pub(super) observed_size: u64,
}

/// Shared pre-commit re-verification under the `IMMEDIATE` write lock for both
/// move and copy recovery finalization. Each caller still applies its own
/// operation-specific preconditions and commit mutations.
pub(super) fn reverify_locked_commit_in_tx(
    db: &Database,
    tx: &Transaction<'_>,
    host_id: &str,
    identity_req: IdentityRequirement,
    row: &JournalRow,
    expected_decision: PlannedDecision,
    kind_label: &str,
) -> DbResult<Result<VerifiedLockedCommit, (RecoverAction, String, String)>> {
    match check_entry_still_consistent_in_tx(tx, row)? {
        EntryPrecondition::Ready => {}
        EntryPrecondition::StateChanged(cur) => {
            return Ok(Err((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry state changed concurrently before recovery commit".to_string(),
            )));
        }
        EntryPrecondition::RowModified(cur) => {
            return Ok(Err((
                RecoverAction::SkippedAlreadyChanged,
                cur,
                "journal entry fields changed concurrently before recovery commit".to_string(),
            )));
        }
        EntryPrecondition::ReferenceMismatch(reason) => {
            return Ok(Err((RecoverAction::Held, row.state.clone(), reason)));
        }
    }

    // Re-observe live endpoints under the write lock (dry_run=true -> zero nested DB writes)
    // to defend against destination disappearing or being replaced between plan and commit.
    let (src_obs, src_root, dst_obs, dst_root) =
        observe_entry_endpoints(db, host_id, identity_req, row, true);
    let replanned = plan_entry_recovery(
        db,
        row,
        src_obs.as_ref(),
        src_root.as_deref(),
        dst_obs.as_ref(),
        dst_root.as_deref(),
    )?;
    if replanned != expected_decision {
        return Ok(Err((
            RecoverAction::Held,
            row.state.clone(),
            format!("pre-commit re-verification changed {kind_label} recovery decision ({replanned:?}); holding"),
        )));
    }
    let Some(EntityObservation::Matched {
        actual_hash,
        byte_size,
    }) = dst_obs
    else {
        return Ok(Err((
            RecoverAction::Held,
            row.state.clone(),
            "destination is no longer matched at commit time; holding".to_string(),
        )));
    };

    Ok(Ok(VerifiedLockedCommit {
        dst_root,
        observed_hash: actual_hash,
        observed_size: byte_size,
    }))
}