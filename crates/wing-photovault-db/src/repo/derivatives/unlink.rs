use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{DbError, DbResult};
use crate::model::{UnlinkAffectedFile, UnlinkDerivativePlan};

pub(super) fn plan_unlink(
    conn: &Connection,
    file_id: i64,
    all_copies: bool,
) -> DbResult<UnlinkDerivativePlan> {
    struct UnlinkTargetRow {
        old_asset_opt: Option<i64>,
        content_id_opt: Option<i64>,
        storage_id: String,
        rel_path: String,
        role: String,
        presence: String,
    }

    let row = conn
        .query_row(
            "SELECT asset_id, content_id, (SELECT id FROM storage_config WHERE storage_key=files.storage_key), rel_path, role, presence
             FROM files
             WHERE id = ?1",
            params![file_id],
            |r| {
                Ok(UnlinkTargetRow {
                    old_asset_opt: r.get(0)?,
                    content_id_opt: r.get(1)?,
                    storage_id: r.get(2)?,
                    rel_path: r.get(3)?,
                    role: r.get(4)?,
                    presence: r.get(5)?,
                })
            },
        )
        .optional()?;
    let Some(UnlinkTargetRow {
        old_asset_opt,
        content_id_opt,
        storage_id,
        rel_path,
        role,
        presence,
    }) = row
    else {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} not found in catalog"
        )));
    };
    if role != "exported" {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} ({storage_id}:{rel_path}) has role '{role}', not 'exported'"
        )));
    }
    if presence != "present" {
        return Err(DbError::InvalidInput(format!(
            "file #{file_id} ({storage_id}:{rel_path}) is not present (presence={presence})"
        )));
    }
    let old_asset_id = old_asset_opt
        .ok_or_else(|| DbError::InvalidInput(format!("file #{file_id} has no parent asset_id")))?;

    let affected_files: Vec<UnlinkAffectedFile> = if let Some(cid) = content_id_opt {
        let mut stmt = conn.prepare(
            "SELECT id, (SELECT id FROM storage_config WHERE storage_key=files.storage_key), rel_path, role, presence
             FROM files
             WHERE content_id = ?1
               AND (asset_id = ?2 OR id = ?3)
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![cid, old_asset_id, file_id], |r| {
                Ok(UnlinkAffectedFile {
                    file_id: r.get(0)?,
                    storage_id: r.get(1)?,
                    rel_path: r.get(2)?,
                    role: r.get(3)?,
                    presence: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    } else {
        vec![UnlinkAffectedFile {
            file_id,
            storage_id: storage_id.clone(),
            rel_path: rel_path.clone(),
            role,
            presence,
        }]
    };

    if affected_files.len() > 1 && !all_copies {
        let copies_desc: Vec<String> = affected_files
            .iter()
            .map(|f| {
                format!(
                    "#{} {}:/{} (role={}, presence={})",
                    f.file_id, f.storage_id, f.rel_path, f.role, f.presence
                )
            })
            .collect();
        return Err(DbError::InvalidInput(format!(
            "refusing single-file unlink for file #{file_id} ({storage_id}:/{rel_path}): {} copies share the same content on asset #{old_asset_id} [{}]. Re-run with `--all-copies` to unlink all copies of this content together.",
            affected_files.len(),
            copies_desc.join(", ")
        )));
    }

    Ok(UnlinkDerivativePlan {
        file_id,
        storage_id,
        rel_path,
        old_asset_id,
        content_id: content_id_opt,
        affected_files,
    })
}
