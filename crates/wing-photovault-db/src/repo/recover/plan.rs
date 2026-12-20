use std::path::Path;

use rusqlite::{params, OptionalExtension};

use crate::database::Database;
use crate::error::DbResult;
use crate::model::{JournalOpType, JournalRow, JournalState};
use crate::repo::retention::RetentionKind;

use super::observe::check_same_physical_file_for_backup;
use super::{parse_hash_algo, EntityObservation, PlannedDecision};
fn verify_source_catalog_row(
    conn: &rusqlite::Connection,
    row: &JournalRow,
) -> DbResult<Result<(), String>> {
    let (Some(src_st), Some(src_rel), Some(file_id), Some(exp_algo), Some(exp_hash)) = (
        row.src_storage_id.as_deref(),
        row.src_rel_path.as_deref(),
        row.file_id,
        row.expected_algo.as_deref(),
        row.expected_hash.as_deref(),
    ) else {
        return Ok(Err(
            "missing source storage/path/hash metadata or file_id".to_string(),
        ));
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
    let Some((Some(_), src_aid, cur_src_st, cur_src_rel, cur_algo, cur_hash)) = src_file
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
    Ok(Ok(()))
}

fn dst_has_matching_catalog_file(
    db: &Database,
    dst_storage_id: &str,
    dst_rel_path: &str,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
) -> DbResult<bool> {
    let (Some(algo), Some(hash)) = (
        expected_algo.filter(|s| !s.is_empty()),
        expected_hash.filter(|s| !s.is_empty()),
    ) else {
        return Ok(false);
    };
    let found: bool = db.conn().query_row(
        "SELECT EXISTS(
            SELECT 1 FROM files f
            JOIN storage_config sc ON sc.storage_key = f.storage_key
            JOIN contents c ON c.id = f.content_id
            WHERE sc.id = ?1
              AND f.rel_path = ?2
              AND f.presence = 'present'
              AND LOWER(c.hash_algo) = LOWER(?3)
              AND c.hash_hex = ?4
        )",
        params![dst_storage_id, dst_rel_path, algo, hash],
        |r| r.get(0),
    )?;
    Ok(found)
}

fn dst_has_retained_row(db: &Database, dst_storage_id: &str, dst_rel_path: &str) -> DbResult<bool> {
    let found: bool = db.conn().query_row(
        "SELECT EXISTS(
            SELECT 1 FROM retained r
            JOIN storage_config sc ON sc.storage_key = r.storage_key
            WHERE sc.id = ?1 AND r.held_path = ?2
        )",
        params![dst_storage_id, dst_rel_path],
        |r| r.get(0),
    )?;
    Ok(found)
}

pub(super) fn plan_entry_recovery(
    db: &Database,
    row: &JournalRow,
    src_obs: Option<&EntityObservation>,
    src_root: Option<&Path>,
    dst_obs: Option<&EntityObservation>,
    dst_root: Option<&Path>,
) -> DbResult<PlannedDecision> {
    let Some(state) = JournalState::parse_str(&row.state) else {
        return Ok(PlannedDecision::Hold {
            reason: format!("unrecognized journal state '{}'", row.state),
        });
    };
    let Some(op) = JournalOpType::parse_str(&row.op_type) else {
        return Ok(PlannedDecision::Hold {
            reason: format!("unrecognized operation type '{}'", row.op_type),
        });
    };

    // Any unavailable or unverifiable entity -> hold immediately (never guess or mark missing).
    for (label, obs) in [("source", src_obs), ("destination", dst_obs)] {
        if let Some(o) = obs {
            match o {
                EntityObservation::Unavailable { reason } => {
                    return Ok(PlannedDecision::Hold {
                        reason: format!("{label} unavailable: {reason}"),
                    });
                }
                EntityObservation::Unverifiable { reason } => {
                    return Ok(PlannedDecision::Hold {
                        reason: format!("{label} unverifiable: {reason}"),
                    });
                }
                _ => {}
            }
        }
    }

    match op {
        JournalOpType::Move => match (src_obs, dst_obs) {
            (
                Some(EntityObservation::Missing),
                Some(EntityObservation::Matched { .. }),
            ) if state == JournalState::Verified => Ok(PlannedDecision::FinalizeMoveCommit),
            (
                Some(EntityObservation::Missing),
                Some(EntityObservation::Matched { .. }),
            ) => Ok(PlannedDecision::Hold {
                reason: format!(
                    "source is missing and destination matches, but journal state is '{}' (not 'verified'); holding for explicit review",
                    state.as_str()
                ),
            }),
            (Some(EntityObservation::Matched { .. }), Some(EntityObservation::Missing)) => {
                if let Err(reason) = verify_source_catalog_row(&db.conn, row)? {
                    return Ok(PlannedDecision::Hold { reason });
                }
                Ok(PlannedDecision::RollBack {
                    reason: format!(
                        "interrupted move in state '{}': source intact and destination absent; safe to roll back",
                        state.as_str()
                    ),
                })
            }
            (Some(EntityObservation::Matched { .. }), Some(EntityObservation::Matched { .. })) => {
                Ok(PlannedDecision::Hold {
                    reason: "both source and destination exist with matching verified hash; preserving original for explicit operator review".to_string(),
                })
            }
            (Some(EntityObservation::Missing), Some(EntityObservation::Missing)) => {
                Ok(PlannedDecision::Hold {
                    reason: "both source and destination are missing on online mounts; holding without committing or rolling back".to_string(),
                })
            }
            (_, Some(EntityObservation::DifferentContent { .. })) => Ok(PlannedDecision::Hold {
                reason: "destination contains differing content; refusing to overwrite or resolve"
                    .to_string(),
            }),
            (Some(EntityObservation::DifferentContent { .. }), _) => Ok(PlannedDecision::Hold {
                reason: "source contains differing content from journal expectation; holding"
                    .to_string(),
            }),
            _ => Ok(PlannedDecision::Hold {
                reason: "incomplete source/destination metadata in move journal entry".to_string(),
            }),
        },
        JournalOpType::Backup | JournalOpType::Ingest => {
            let (Some(dst_st), Some(dst_rel)) =
                (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref())
            else {
                return Ok(PlannedDecision::Hold {
                    reason: "missing destination storage/path in journal entry".to_string(),
                });
            };
            let already_in_catalog = dst_has_matching_catalog_file(
                db,
                dst_st,
                dst_rel,
                row.expected_algo.as_deref(),
                row.expected_hash.as_deref(),
            )?;

            match dst_obs {
                Some(EntityObservation::Matched { .. }) => {
                    if op == JournalOpType::Backup {
                        if let Some(reason) =
                            check_same_physical_file_for_backup(row, src_root, dst_root)
                        {
                            return Ok(PlannedDecision::Hold { reason });
                        }
                    }
                    if already_in_catalog {
                        Ok(PlannedDecision::ResolveSuperseded {
                            reason: "destination already registered in catalog and verified on disk with matching hash".to_string(),
                        })
                    } else if state == JournalState::Verified {
                        Ok(PlannedDecision::FinalizeCopyCommit)
                    } else {
                        Ok(PlannedDecision::Hold {
                            reason: format!(
                                "destination file matches expected hash on disk but journal is '{}' (not 'verified') and not yet in catalog; holding to avoid adopting unverified file",
                                state.as_str()
                            ),
                        })
                    }
                }
                Some(EntityObservation::Missing) => {
                    if !matches!(src_obs, Some(EntityObservation::Matched { .. })) {
                        return Ok(PlannedDecision::Hold {
                            reason: format!(
                                "{} destination is absent and source cannot be verified as intact; holding",
                                op.as_str()
                            ),
                        });
                    }
                    Ok(PlannedDecision::RollBack {
                        reason: format!(
                            "interrupted {} in state '{}': source intact and destination absent; safe to roll back",
                            op.as_str(),
                            state.as_str()
                        ),
                    })
                }
                Some(EntityObservation::DifferentContent { .. }) => Ok(PlannedDecision::Hold {
                    reason: "destination contains differing content; refusing to overwrite or resolve".to_string(),
                }),
                _ => Ok(PlannedDecision::Hold {
                    reason: "unable to inspect destination file".to_string(),
                }),
            }
        }
        JournalOpType::TrashPut
        | JournalOpType::Quarantine
        | JournalOpType::QuarantineToTrash
        | JournalOpType::TrashRestore
        | JournalOpType::Restore => {
            if matches!(state, JournalState::Planned | JournalState::Copied)
                && matches!(src_obs, Some(EntityObservation::Matched { .. }))
                && matches!(dst_obs, Some(EntityObservation::Missing))
            {
                let has_retained = match (row.dst_storage_id.as_deref(), row.dst_rel_path.as_deref()) {
                    (Some(s), Some(p)) => dst_has_retained_row(db, s, p)?,
                    _ => false,
                };
                if !has_retained {
                    let source = match op {
                        JournalOpType::TrashPut | JournalOpType::Quarantine => {
                            verify_source_catalog_row(&db.conn, row)?
                        }
                        _ => verify_d9_source_retained(db, row, op)?,
                    };
                    if let Err(reason) = source {
                        return Ok(PlannedDecision::Hold { reason });
                    }
                    return Ok(PlannedDecision::RollBack {
                        reason: format!(
                            "interrupted {} in state '{}': source intact, destination absent, no retained row; safe to roll back",
                            op.as_str(),
                            state.as_str()
                        ),
                    });
                }
            }
            Ok(PlannedDecision::Hold {
                reason: format!(
                    "retention operation '{}' in state '{}' requires explicit review (preserving retention_history/retained invariants)",
                    op.as_str(),
                    state.as_str()
                ),
            })
        }
        JournalOpType::TrashDelete => {
            if state == JournalState::Planned
                && matches!(src_obs, Some(EntityObservation::Matched { .. }))
            {
                if let Err(reason) = verify_d9_source_retained(db, row, op)? {
                    return Ok(PlannedDecision::Hold { reason });
                }
                return Ok(PlannedDecision::RollBack {
                    reason: "interrupted trash_delete in state 'planned': held file still intact; safe to roll back".to_string(),
                });
            }
            Ok(PlannedDecision::Hold {
                reason: format!(
                    "trash_delete in state '{}' requires explicit review (preserving retention_history/retained invariants)",
                    state.as_str()
                ),
            })
        }
        other => Ok(PlannedDecision::Hold {
            reason: format!(
                "operation type '{}' does not support automated recovery; holding for explicit review",
                other.as_str()
            ),
        }),
    }
}

/// Extract the JSON payload from `d9_recovery={...}` inside `journal_history.error_message`.
///
/// Supports trailing suffixes such as ` | commit_error: ...` appended by D9 error paths.
fn parse_d9_recovery_meta(error_message: Option<&str>) -> Option<serde_json::Value> {
    let msg = error_message?;
    let idx = msg.find("d9_recovery=")?;
    let after = &msg[idx + "d9_recovery=".len()..];
    let val = serde_json::Deserializer::from_str(after)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    val.is_object().then_some(val)
}

/// Verify that a D9 retention-source operation (`restore`, `trash_restore`,
/// `quarantine_to_trash`, `trash_delete`) still refers to a live, open `retained` +
/// `retention_history` row whose event ID, kind, storage/held path, and content digest
/// match the journal entry and `d9_recovery` metadata.
fn verify_d9_source_retained(
    db: &Database,
    row: &JournalRow,
    op: JournalOpType,
) -> DbResult<Result<(), String>> {
    let (expected_kind, id_key) = match op {
        JournalOpType::Restore => (RetentionKind::Quarantine, "event_id"),
        JournalOpType::TrashRestore => (RetentionKind::Trash, "event_id"),
        JournalOpType::QuarantineToTrash => (RetentionKind::Quarantine, "source_event_id"),
        JournalOpType::TrashDelete => (RetentionKind::Trash, "event_id"),
        _ => return Ok(Ok(())),
    };

    if row.file_id.is_some() {
        return Ok(Err(format!(
            "retention operation '{}' unexpectedly carries file_id={:?}; holding",
            op.as_str(),
            row.file_id
        )));
    }

    let Some(meta) = parse_d9_recovery_meta(row.error_message.as_deref()) else {
        return Ok(Err(format!(
            "retention operation '{}' is missing valid d9_recovery metadata; holding",
            op.as_str()
        )));
    };
    if meta.get("op").and_then(|v| v.as_str()) != Some(op.as_str()) {
        return Ok(Err(format!(
            "d9_recovery op ({:?}) does not match journal op '{}'; holding",
            meta.get("op"),
            op.as_str()
        )));
    }
    let Some(event_id) = meta.get(id_key).and_then(|v| v.as_i64()) else {
        return Ok(Err(format!(
            "d9_recovery metadata is missing integer '{id_key}' for '{}'; holding",
            op.as_str()
        )));
    };

    let Some(active) = db.get_active_retention(event_id)? else {
        return Ok(Err(format!(
            "active retained row for event_id={event_id} not found or already closed for '{}'; holding",
            op.as_str()
        )));
    };
    if active.kind != expected_kind {
        return Ok(Err(format!(
            "retained event_id={event_id} has kind '{}', expected '{}' for '{}'; holding",
            active.kind.as_str(),
            expected_kind.as_str(),
            op.as_str()
        )));
    }
    if active.original_storage != active.storage_id {
        return Ok(Err(format!(
            "retained event_id={event_id} storage mismatch between retained ('{}') and retention_history ('{}'); holding",
            active.storage_id, active.original_storage
        )));
    }
    // ActiveRetentionRow exposes retained.held_path, not the historical path.
    let history_matches: bool = db.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM retention_history
                       WHERE event_id = ?1 AND held_path = ?2 AND outcome IS NULL)",
        params![event_id, row.src_rel_path],
        |r| r.get(0),
    )?;
    if !history_matches {
        return Ok(Err(format!(
            "retention_history.held_path for event_id={event_id} does not match journal source {:?}; holding",
            row.src_rel_path
        )));
    }
    if Some(active.storage_id.as_str()) != row.src_storage_id.as_deref()
        || Some(active.held_path.as_str()) != row.src_rel_path.as_deref()
    {
        return Ok(Err(format!(
            "retained event_id={event_id} location '{}:{}' does not match journal source '{:?}:{:?}'; holding",
            active.storage_id, active.held_path, row.src_storage_id, row.src_rel_path
        )));
    }
    if parse_hash_algo(row.expected_algo.as_deref()) != Some(active.hash_algo)
        || row.expected_hash.as_deref() != Some(active.hash_hex.as_str())
        || row.byte_size.and_then(|b| u64::try_from(b).ok()) != Some(active.bytes)
    {
        return Ok(Err(format!(
            "retained event_id={event_id} content metadata does not match journal entry; holding"
        )));
    }

    if let Some(meta_dst_st) = meta.get("dst_storage_id").and_then(|v| v.as_str()) {
        if row.dst_storage_id.as_deref() != Some(meta_dst_st) {
            return Ok(Err(format!(
                "d9_recovery dst_storage_id '{meta_dst_st}' does not match journal dst_storage_id {:?}; holding",
                row.dst_storage_id
            )));
        }
    }
    if let Some(meta_dst_rel) = meta.get("dst_rel_path").and_then(|v| v.as_str()) {
        if row.dst_rel_path.as_deref() != Some(meta_dst_rel) {
            return Ok(Err(format!(
                "d9_recovery dst_rel_path '{meta_dst_rel}' does not match journal dst_rel_path {:?}; holding",
                row.dst_rel_path
            )));
        }
    }

    let content_row: Option<(String, String, i64)> = db
        .conn
        .query_row(
            "SELECT hash_algo, hash_hex, byte_size FROM contents WHERE id = ?1",
            params![active.content_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((c_algo, c_hash, c_size)) = content_row else {
        return Ok(Err(format!(
            "retained event_id={event_id} references missing content_id={}; holding",
            active.content_id
        )));
    };
    if parse_hash_algo(Some(&c_algo)) != Some(active.hash_algo)
        || c_hash != active.hash_hex
        || u64::try_from(c_size).ok() != Some(active.bytes)
    {
        return Ok(Err(format!(
            "retained event_id={event_id} disagrees with contents row {}; holding",
            active.content_id
        )));
    }

    Ok(Ok(()))
}
