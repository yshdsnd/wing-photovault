//! D4: Content 0/1 Asset membership (`asset_contents`) and permanent public ID /
//! old-ID resolution (`asset_redirects`).
//!
//! Design contract: `docs/development/schema-v11.md` §D4 / §D4・D11b, `docs/development/benchmarks/b1-asset-contents.md`,
//! and `docs/development/schema-v11.sql`.

use std::collections::BTreeMap;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{DbError, DbResult};
use crate::v11::metadata::{recompute_asset_metadata_in_tx, OffsetConflict};
use crate::v11::schema::read_and_validate_catalog_generation;
use crate::v11::time::{
    now_utc_ns, validate_capture_subsec, validate_offset_minutes, TimeFieldLocation,
};
use crate::v11::V11Database;

/// Full row from v11 `assets` (also serialized losslessly into `asset_redirects.snapshot_json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct V11AssetRow {
    pub id: i64,
    pub public_id: String,
    pub legacy_protected: bool,
    pub captured_at: Option<String>,
    pub captured_subsec: Option<String>,
    pub captured_offset_minutes: Option<i32>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub camera_serial: Option<String>,
    pub lens_model_raw: Option<String>,
    pub lens_model: Option<String>,
    pub focal_length_mm: Option<f64>,
    pub focal_length_35mm: Option<f64>,
    pub f_number: Option<f64>,
    pub shutter_speed_s: Option<f64>,
    pub shutter_speed_str: Option<String>,
    pub iso: Option<i64>,
    pub exposure_bias: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub orientation: Option<i64>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
    pub duration_ms: Option<i64>,
    pub fps: Option<f64>,
    pub rating: i64,
    pub pick_status: String,
    pub is_favorite: bool,
    pub hot_pinned: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Row from `asset_redirects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetRedirectRow {
    pub old_id: i64,
    pub public_id: String,
    pub asset_id: i64,
    pub snapshot_json: String,
}

/// Resolution result for either a live asset or a permanently redirected merged alias.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedAsset {
    pub asset: V11AssetRow,
    pub via_redirect: Option<AssetRedirectRow>,
}

/// Input for creating a new v11 `assets` row.
#[derive(Debug, Clone, Default)]
pub struct CreateAssetInput {
    pub public_id: Option<String>,
    pub captured_at: Option<String>,
    pub captured_subsec: Option<String>,
    pub captured_offset_minutes: Option<i32>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub rating: i64,
    pub pick_status: Option<String>,
    pub is_favorite: bool,
    pub hot_pinned: bool,
}

/// Result of assigning or moving a content's membership in `asset_contents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MembershipChangeReport {
    pub content_id: i64,
    pub previous_asset_id: Option<i64>,
    pub target_asset_id: i64,
    pub files_cascaded: u64,
    pub retained_cascaded: u64,
    pub offset_conflicts: Vec<OffsetConflict>,
    pub new_catalog_generation: i64,
}

/// Result of detaching all copies of a content from its asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnlinkContentReport {
    pub content_id: i64,
    pub previous_asset_id: Option<i64>,
    pub files_unlinked: u64,
    pub retained_unlinked: u64,
    pub offset_conflicts: Vec<OffsetConflict>,
    pub new_catalog_generation: i64,
}

/// Result of merging `source_asset_id` into `target_asset_id` with permanent alias preservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeAssetReport {
    pub source_asset_id: i64,
    pub source_public_id: String,
    pub target_asset_id: i64,
    pub target_public_id: String,
    pub contents_moved: u64,
    pub redirects_repointed: u64,
    pub offset_conflicts: Vec<OffsetConflict>,
    pub new_catalog_generation: i64,
}

pub(crate) fn bump_v11_catalog_generation(tx: &Transaction<'_>) -> DbResult<i64> {
    let cur = read_and_validate_catalog_generation(tx)?;
    let next = cur
        .checked_add(1)
        .ok_or_else(|| DbError::InvalidInput("catalog_generation overflow".into()))?;
    tx.execute(
        "UPDATE catalog_meta SET value = ?1, updated_at = datetime('now')
         WHERE key = 'catalog_generation'",
        params![next.to_string()],
    )?;
    Ok(next)
}

const ASSET_SELECT_COLS: &str = "
    id, public_id, legacy_protected, captured_at, captured_subsec, captured_offset_minutes,
    camera_make, camera_model, camera_serial, lens_model_raw, lens_model,
    focal_length_mm, focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
    iso, exposure_bias, width, height, orientation, gps_lat, gps_lon, duration_ms, fps,
    rating, pick_status, is_favorite, hot_pinned, created_at, updated_at
";

fn row_to_asset(r: &rusqlite::Row<'_>) -> rusqlite::Result<V11AssetRow> {
    Ok(V11AssetRow {
        id: r.get(0)?,
        public_id: r.get(1)?,
        legacy_protected: r.get::<_, i64>(2)? != 0,
        captured_at: r.get(3)?,
        captured_subsec: r.get(4)?,
        captured_offset_minutes: r.get(5)?,
        camera_make: r.get(6)?,
        camera_model: r.get(7)?,
        camera_serial: r.get(8)?,
        lens_model_raw: r.get(9)?,
        lens_model: r.get(10)?,
        focal_length_mm: r.get(11)?,
        focal_length_35mm: r.get(12)?,
        f_number: r.get(13)?,
        shutter_speed_s: r.get(14)?,
        shutter_speed_str: r.get(15)?,
        iso: r.get(16)?,
        exposure_bias: r.get(17)?,
        width: r.get(18)?,
        height: r.get(19)?,
        orientation: r.get(20)?,
        gps_lat: r.get(21)?,
        gps_lon: r.get(22)?,
        duration_ms: r.get(23)?,
        fps: r.get(24)?,
        rating: r.get(25)?,
        pick_status: r.get(26)?,
        is_favorite: r.get::<_, i64>(27)? != 0,
        hot_pinned: r.get::<_, i64>(28)? != 0,
        created_at: r.get(29)?,
        updated_at: r.get(30)?,
    })
}

fn fetch_live_asset(conn: &rusqlite::Connection, asset_id: i64) -> DbResult<Option<V11AssetRow>> {
    conn.query_row(
        &format!("SELECT {ASSET_SELECT_COLS} FROM assets WHERE id = ?1"),
        params![asset_id],
        row_to_asset,
    )
    .optional()
    .map_err(Into::into)
}

fn fetch_live_asset_by_public_id(
    conn: &rusqlite::Connection,
    public_id: &str,
) -> DbResult<Option<V11AssetRow>> {
    conn.query_row(
        &format!("SELECT {ASSET_SELECT_COLS} FROM assets WHERE public_id = ?1"),
        params![public_id],
        row_to_asset,
    )
    .optional()
    .map_err(Into::into)
}

fn row_to_redirect(r: &rusqlite::Row<'_>) -> rusqlite::Result<AssetRedirectRow> {
    Ok(AssetRedirectRow {
        old_id: r.get(0)?,
        public_id: r.get(1)?,
        asset_id: r.get(2)?,
        snapshot_json: r.get(3)?,
    })
}

impl V11Database {
    /// Create a new live Asset on the normal product write path with a required non-empty
    /// `public_id` (UUIDv7 by default).
    ///
    /// Enforces D3b validation on `captured_subsec` (rejects empty string, non-digits, >9 digits;
    /// preserves leading zeros) and `captured_offset_minutes` (`-1439..=1439`) before inserting.
    /// Legacy/migration paths that must preserve unvalidated raw v10 text are separate from this
    /// normal creation API.
    ///
    /// SQLite's `protect_alias` trigger automatically rejects reusing any `public_id` or `id`
    /// reserved in `asset_redirects`.
    pub fn create_asset(&self, input: &CreateAssetInput) -> DbResult<V11AssetRow> {
        let public_id = match &input.public_id {
            Some(pid) => {
                if pid.is_empty() || pid.trim() != pid {
                    return Err(DbError::InvalidInput(format!(
                        "invalid asset public_id '{pid}': must be non-empty without surrounding whitespace"
                    )));
                }
                pid.clone()
            }
            None => Uuid::now_v7().to_string(),
        };
        let validated_subsec = validate_capture_subsec(
            input.captured_subsec.as_deref(),
            &TimeFieldLocation::new("assets", "captured_subsec", &public_id),
        )?;
        let validated_offset = match input.captured_offset_minutes {
            Some(off) => Some(validate_offset_minutes(
                off,
                Some(&TimeFieldLocation::new(
                    "assets",
                    "captured_offset_minutes",
                    &public_id,
                )),
            )?),
            None => None,
        };
        let pick_status = input
            .pick_status
            .as_deref()
            .unwrap_or("unreviewed");
        let now = now_utc_ns()?;

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO assets (
                public_id, captured_at, captured_subsec, captured_offset_minutes,
                camera_make, camera_model, lens_model,
                rating, pick_status, is_favorite, hot_pinned, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
                public_id,
                input.captured_at,
                validated_subsec,
                validated_offset,
                input.camera_make,
                input.camera_model,
                input.lens_model,
                input.rating,
                pick_status,
                i64::from(input.is_favorite),
                i64::from(input.hot_pinned),
                now,
            ],
        )?;
        let id = tx.last_insert_rowid();
        bump_v11_catalog_generation(&tx)?;
        let row = fetch_live_asset(&tx, id)?
            .ok_or_else(|| DbError::InvalidInput(format!("newly created asset #{id} not found")))?;
        tx.commit()?;
        Ok(row)
    }

    /// Resolve an Asset by `public_id`, transparently following permanent `asset_redirects`
    /// to the current live Asset within a single consistent read snapshot.
    pub fn resolve_asset_by_public_id(&self, public_id: &str) -> DbResult<Option<ResolvedAsset>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        if let Some(live) = fetch_live_asset_by_public_id(&tx, public_id)? {
            return Ok(Some(ResolvedAsset {
                asset: live,
                via_redirect: None,
            }));
        }
        let redirect: Option<AssetRedirectRow> = tx
            .query_row(
                "SELECT old_id, public_id, asset_id, snapshot_json
                 FROM asset_redirects WHERE public_id = ?1",
                params![public_id],
                row_to_redirect,
            )
            .optional()?;
        let Some(redir) = redirect else {
            return Ok(None);
        };
        let live = fetch_live_asset(&tx, redir.asset_id)?.ok_or_else(|| {
            DbError::UnsupportedSchema(format!(
                "dangling asset_redirect for public_id '{}' -> missing live asset #{}",
                public_id, redir.asset_id
            ))
        })?;
        Ok(Some(ResolvedAsset {
            asset: live,
            via_redirect: Some(redir),
        }))
    }

    /// Resolve an Asset by internal `asset_id` (live `assets.id` or merged `asset_redirects.old_id`)
    /// within a single consistent read snapshot.
    pub fn resolve_asset_by_id(&self, asset_id: i64) -> DbResult<Option<ResolvedAsset>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        if let Some(live) = fetch_live_asset(&tx, asset_id)? {
            return Ok(Some(ResolvedAsset {
                asset: live,
                via_redirect: None,
            }));
        }
        let redirect: Option<AssetRedirectRow> = tx
            .query_row(
                "SELECT old_id, public_id, asset_id, snapshot_json
                 FROM asset_redirects WHERE old_id = ?1",
                params![asset_id],
                row_to_redirect,
            )
            .optional()?;
        let Some(redir) = redirect else {
            return Ok(None);
        };
        let live = fetch_live_asset(&tx, redir.asset_id)?.ok_or_else(|| {
            DbError::UnsupportedSchema(format!(
                "dangling asset_redirect for old_id #{} -> missing live asset #{}",
                asset_id, redir.asset_id
            ))
        })?;
        Ok(Some(ResolvedAsset {
            asset: live,
            via_redirect: Some(redir),
        }))
    }

    /// Count live Assets only (NEVER double-counts merged aliases in `asset_redirects`).
    pub fn count_live_assets(&self) -> DbResult<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM assets", [], |r| r.get(0))
            .map_err(Into::into)
    }

    /// List live Assets ordered by `id ASC` (NEVER double-counts merged aliases).
    pub fn list_live_assets(&self) -> DbResult<Vec<V11AssetRow>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {ASSET_SELECT_COLS} FROM assets ORDER BY id ASC"))?;
        let rows = stmt
            .query_map([], row_to_asset)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// List all permanent aliases pointing to `asset_id` (uses `redirects_target` index).
    pub fn list_redirects_for_asset(&self, asset_id: i64) -> DbResult<Vec<AssetRedirectRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT old_id, public_id, asset_id, snapshot_json
             FROM asset_redirects WHERE asset_id = ?1 ORDER BY old_id ASC",
        )?;
        let rows = stmt
            .query_map(params![asset_id], row_to_redirect)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Return the single Asset owning `content_id` (0 or 1), if assigned.
    pub fn get_content_asset(&self, content_id: i64) -> DbResult<Option<i64>> {
        self.conn
            .query_row(
                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                params![content_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Return all `content_id`s currently belonging to `asset_id`.
    pub fn list_asset_contents(&self, asset_id: i64) -> DbResult<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_id FROM asset_contents WHERE asset_id = ?1 ORDER BY content_id ASC",
        )?;
        let rows = stmt
            .query_map(params![asset_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Assign an unassigned Content to `target_asset_id`, OR atomically move an already-assigned
    /// Content (and ALL its confirmed `files` copies and `retained` rows via `ON UPDATE CASCADE`)
    /// to `target_asset_id`.
    ///
    /// - Clears `chosen` before updating `asset_contents` (D1/D4 ordering contract).
    /// - Refuses non-live / redirected `target_asset_id`.
    /// - Does NOT silently bind undetermined (`asset_id IS NULL`) files.
    /// - Bumps `catalog_generation` in the same transaction; rolls back completely on failure.
    pub fn assign_content_to_asset(
        &self,
        content_id: i64,
        target_asset_id: i64,
    ) -> DbResult<MembershipChangeReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let content_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM contents WHERE id = ?1)",
            params![content_id],
            |r| r.get(0),
        )?;
        if !content_exists {
            return Err(DbError::InvalidInput(format!(
                "unknown content #{content_id}"
            )));
        }
        let target_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM assets WHERE id = ?1)",
            params![target_asset_id],
            |r| r.get(0),
        )?;
        if !target_exists {
            return Err(DbError::InvalidInput(format!(
                "target asset #{target_asset_id} does not exist as a live asset"
            )));
        }

        let current_asset: Option<i64> = tx
            .query_row(
                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                params![content_id],
                |r| r.get(0),
            )
            .optional()?;

        if current_asset == Some(target_asset_id) {
            let gen = read_and_validate_catalog_generation(&tx)?;
            tx.commit()?;
            return Ok(MembershipChangeReport {
                content_id,
                previous_asset_id: current_asset,
                target_asset_id,
                files_cascaded: 0,
                retained_cascaded: 0,
                offset_conflicts: Vec::new(),
                new_catalog_generation: gen,
            });
        }

        let (files_cascaded, retained_cascaded) = match current_asset {
            None => {
                tx.execute(
                    "INSERT INTO asset_contents (asset_id, content_id) VALUES (?1, ?2)",
                    params![target_asset_id, content_id],
                )?;
                (0u64, 0u64)
            }
            Some(old_asset_id) => {
                ensure_no_pending_journal_for_content(&tx, content_id, old_asset_id)?;
                let files_cnt: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND asset_id = ?2",
                    params![content_id, old_asset_id],
                    |r| r.get(0),
                )?;
                let retained_cnt: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM retained WHERE content_id = ?1 AND asset_id = ?2",
                    params![content_id, old_asset_id],
                    |r| r.get(0),
                )?;

                // D4 ordering contract: clear `chosen` BEFORE updating `asset_contents`.
                tx.execute(
                    "DELETE FROM chosen WHERE asset_id = ?1 AND content_id = ?2",
                    params![old_asset_id, content_id],
                )?;
                // `ON UPDATE CASCADE` atomically updates all confirmed `files` and `retained` copies.
                tx.execute(
                    "UPDATE asset_contents SET asset_id = ?1 WHERE content_id = ?2",
                    params![target_asset_id, content_id],
                )?;
                (files_cnt as u64, retained_cnt as u64)
            }
        };

        let mut offset_conflicts = Vec::new();
        if let Some(old_asset_id) = current_asset {
            let (_, _, conflict) = recompute_asset_metadata_in_tx(&tx, old_asset_id, true)?;
            if let Some(c) = conflict {
                offset_conflicts.push(c);
            }
        }
        let (_, _, target_conflict) = recompute_asset_metadata_in_tx(&tx, target_asset_id, true)?;
        if let Some(c) = target_conflict {
            offset_conflicts.push(c);
        }

        let new_gen = bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(MembershipChangeReport {
            content_id,
            previous_asset_id: current_asset,
            target_asset_id,
            files_cascaded,
            retained_cascaded,
            offset_conflicts,
            new_catalog_generation: new_gen,
        })
    }

    /// Bind an undetermined (`asset_id IS NULL`) file row to `target_asset_id`.
    ///
    /// Fails closed if the file's `content_id` already belongs to a DIFFERENT asset
    /// (enforcing the B1 0/1-parent invariant — never creates a 2-parent conflict).
    pub fn bind_file_to_asset(
        &self,
        file_id: i64,
        target_asset_id: i64,
    ) -> DbResult<Option<OffsetConflict>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT content_id, asset_id FROM files WHERE id = ?1",
                params![file_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((content_id_opt, existing_file_asset)) = row else {
            return Err(DbError::InvalidInput(format!("unknown file #{file_id}")));
        };
        let Some(content_id) = content_id_opt else {
            return Err(DbError::InvalidInput(format!(
                "file #{file_id} has NULL content_id and cannot be bound via asset_contents"
            )));
        };
        if let Some(cur_a) = existing_file_asset {
            if cur_a == target_asset_id {
                tx.commit()?;
                return Ok(None);
            }
            return Err(DbError::InvalidInput(format!(
                "file #{file_id} (content #{content_id}) is already bound to asset #{cur_a}; move the content atomically via assign_content_to_asset"
            )));
        }

        let pending_file_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM journal_pending WHERE file_id = ?1",
            params![file_id],
            |r| r.get(0),
        )?;
        if pending_file_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing to bind file #{file_id}: {pending_file_refs} pending journal operation(s) still reference it"
            )));
        }

        let target_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM assets WHERE id = ?1)",
            params![target_asset_id],
            |r| r.get(0),
        )?;
        if !target_exists {
            return Err(DbError::InvalidInput(format!(
                "target asset #{target_asset_id} does not exist as a live asset"
            )));
        }

        let content_owner: Option<i64> = tx
            .query_row(
                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                params![content_id],
                |r| r.get(0),
            )
            .optional()?;
        match content_owner {
            Some(owner) if owner != target_asset_id => {
                return Err(DbError::InvalidInput(format!(
                    "membership conflict: content #{content_id} already belongs to asset #{owner}, refusing to bind file #{file_id} to second parent asset #{target_asset_id}"
                )));
            }
            None => {
                tx.execute(
                    "INSERT INTO asset_contents (asset_id, content_id) VALUES (?1, ?2)",
                    params![target_asset_id, content_id],
                )?;
            }
            Some(_) => {}
        }

        tx.execute(
            "UPDATE files SET asset_id = ?1 WHERE id = ?2",
            params![target_asset_id, file_id],
        )?;
        let (_, _, offset_conflict) = recompute_asset_metadata_in_tx(&tx, target_asset_id, true)?;
        bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(offset_conflict)
    }

    /// Attempt to unlink a single file copy from its asset.
    ///
    /// **Fail Closed**: refuses if the file's `content_id` has 2 or more confirmed copies
    /// across `files` and `retained` (single-copy unlink is forbidden under the 0/1-parent
    /// invariant; callers must use `unlink_content_all_copies`).
    pub fn unlink_single_file_copy(&self, file_id: i64) -> DbResult<UnlinkContentReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT content_id, asset_id FROM files WHERE id = ?1",
                params![file_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((Some(content_id), Some(asset_id))) = row else {
            return Err(DbError::InvalidInput(format!(
                "file #{file_id} does not have a confirmed (asset_id, content_id) membership"
            )));
        };

        let files_cnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND asset_id = ?2",
            params![content_id, asset_id],
            |r| r.get(0),
        )?;
        let retained_cnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM retained WHERE content_id = ?1 AND asset_id = ?2",
            params![content_id, asset_id],
            |r| r.get(0),
        )?;
        let total_copies = files_cnt + retained_cnt;
        if total_copies > 1 {
            return Err(DbError::InvalidInput(format!(
                "refusing single-copy unlink for file #{file_id} (content #{content_id} has {total_copies} confirmed copies across files/retained); use unlink_content_all_copies to detach all copies atomically"
            )));
        }

        let report = unlink_content_in_tx(&tx, content_id)?;
        tx.commit()?;
        Ok(report)
    }

    /// Atomically detach ALL confirmed copies (`files` and `retained`) of `content_id` from
    /// its Asset, returning `content_id` to the unassigned (0-parent) state.
    ///
    /// D4 ordering contract: clears `chosen`, NULLs child `files.asset_id` and `retained.asset_id`
    /// FIRST, then deletes `asset_contents` and bumps `catalog_generation`.
    pub fn unlink_content_all_copies(&self, content_id: i64) -> DbResult<UnlinkContentReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let report = unlink_content_in_tx(&tx, content_id)?;
        tx.commit()?;
        Ok(report)
    }

    /// Merge `source_asset_id` into `target_asset_id` atomically, preserving `source`'s
    /// full row snapshot and `public_id` permanently in `asset_redirects`.
    ///
    /// Fail-Closed guards:
    /// - Refuses self-merge (`source == target`) or non-live/already-merged endpoints.
    /// - Refuses any rating, pick_status, is_favorite, hot_pinned, or `metadata_overrides`
    ///   conflict (never silently synthesizes or discards source user decisions).
    /// - Refuses if `journal_pending` still references `source_asset_id`.
    /// - Flattens all existing `asset_redirects` pointing to `source` directly onto `target`
    ///   (no multi-hop chains, no cycles).
    /// - Moves all `source` contents to `target` (cascading to `files` and `retained`),
    ///   deletes `source` from `assets`, then inserts the permanent alias in `asset_redirects`.
    pub fn merge_assets(
        &self,
        source_asset_id: i64,
        target_asset_id: i64,
    ) -> DbResult<MergeAssetReport> {
        Self::merge_staged_assets(&self.conn, source_asset_id, target_asset_id)
    }

    /// Shared by the product and the converter's private, already-open staging connection.
    pub fn merge_staged_assets(
        conn: &rusqlite::Connection,
        source_asset_id: i64,
        target_asset_id: i64,
    ) -> DbResult<MergeAssetReport> {
        if source_asset_id == target_asset_id {
            return Err(DbError::InvalidInput(format!(
                "cannot merge asset #{source_asset_id} into itself (cycle rejected)"
            )));
        }

        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let report = Self::merge_in_tx(&tx, source_asset_id, target_asset_id)?;
        tx.commit()?;
        Ok(report)
    }

    pub(crate) fn merge_in_tx(
        tx: &Transaction<'_>,
        source_asset_id: i64,
        target_asset_id: i64,
    ) -> DbResult<MergeAssetReport> {
        if source_asset_id == target_asset_id {
            return Err(DbError::InvalidInput("self merge".into()));
        }
        let Some(source) = fetch_live_asset(tx, source_asset_id)? else {
            return Err(DbError::InvalidInput(format!(
                "source asset #{source_asset_id} is not a live asset (unknown or already merged)"
            )));
        };
        let Some(target) = fetch_live_asset(tx, target_asset_id)? else {
            return Err(DbError::InvalidInput(format!(
                "target asset #{target_asset_id} is not a live asset (unknown or already merged)"
            )));
        };

        // 0. Refuse non-0/1 integer flag values on either source or target before conflict checks
        //    or snapshot_json serialization (schema-v11.sql allows arbitrary INTEGER in is_favorite / hot_pinned).
        validate_boolean_flag_columns(tx, source.id)?;
        validate_boolean_flag_columns(tx, target.id)?;

        // 1. Refuse user curation conflicts (never silently discard source ratings/picks/flags).
        if source.rating != 0 && source.rating != target.rating {
            return Err(DbError::InvalidInput(format!(
                "refusing ambiguous merge: rating conflict between source #{} (rating={}) and target #{} (rating={})",
                source.id, source.rating, target.id, target.rating
            )));
        }
        if source.pick_status != "unreviewed" && source.pick_status != target.pick_status {
            return Err(DbError::InvalidInput(format!(
                "refusing ambiguous merge: pick_status conflict between source #{} ('{}') and target #{} ('{}')",
                source.id, source.pick_status, target.id, target.pick_status
            )));
        }
        if source.is_favorite && !target.is_favorite {
            return Err(DbError::InvalidInput(format!(
                "refusing ambiguous merge: is_favorite conflict between source #{} (true) and target #{} (false)",
                source.id, target.id
            )));
        }
        if source.hot_pinned && !target.hot_pinned {
            return Err(DbError::InvalidInput(format!(
                "refusing ambiguous merge: hot_pinned conflict between source #{} (true) and target #{} (false)",
                source.id, target.id
            )));
        }
        if source.legacy_protected && !target.legacy_protected {
            return Err(DbError::InvalidInput(format!(
                "refusing ambiguous merge: legacy_protected conflict between source #{} (true) and target #{} (false)",
                source.id, target.id
            )));
        }

        // 1b. Refuse if any file row binds source without a confirmed content_id.
        let unhashed_file_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM files WHERE asset_id = ?1 AND content_id IS NULL",
            params![source.id],
            |r| r.get(0),
        )?;
        if unhashed_file_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing merge of asset #{}: {} file row(s) reference it without a confirmed content_id",
                source.id, unhashed_file_refs
            )));
        }

        // 2. Refuse metadata_overrides conflicts (any override on source not identically present on target).
        let source_overrides = load_asset_overrides(tx, source.id)?;
        if !source_overrides.is_empty() {
            let target_overrides = load_asset_overrides(tx, target.id)?;
            for ((field, origin), src_val) in &source_overrides {
                if target_overrides.get(&(field.clone(), origin.clone())) != Some(src_val) {
                    return Err(DbError::InvalidInput(format!(
                        "refusing ambiguous merge: metadata_overrides conflict on ({field}, {origin}) between source #{} and target #{}",
                        source.id, target.id
                    )));
                }
            }
        }

        // 3. Refuse if any pending journal operation references source directly (asset_id)
        //    OR references any confirmed file copy belonging to source (file_id only).
        let pending_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM journal_pending jp
             WHERE jp.asset_id = ?1
                OR jp.file_id IN (SELECT id FROM files WHERE asset_id = ?1)",
            params![source.id],
            |r| r.get(0),
        )?;
        if pending_refs > 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing merge of asset #{}: {} pending journal operation(s) still reference it or its files",
                source.id, pending_refs
            )));
        }

        // 4. Lossless named-column JSON snapshot of source before deletion
        //    (reject non-finite REAL values that serde_json would silently turn into JSON null).
        validate_finite_real_fields(&source)?;
        let snapshot_json = serde_json::to_string(&source).map_err(|e| {
            DbError::InvalidInput(format!("failed to serialize source asset snapshot: {e}"))
        })?;

        // 5. Clear `chosen` for source, then move all source `asset_contents` -> target
        //    (ON UPDATE CASCADE updates all confirmed `files` and `retained` rows).
        tx.execute("DELETE FROM chosen WHERE asset_id = ?1", params![source.id])?;
        let contents_moved = tx.execute(
            "UPDATE asset_contents SET asset_id = ?1 WHERE asset_id = ?2",
            params![target.id, source.id],
        )? as u64;

        // 6. Flatten existing alias chains so every redirect always points directly to a live asset.
        let redirects_repointed = tx.execute(
            "UPDATE asset_redirects SET asset_id = ?1 WHERE asset_id = ?2",
            params![target.id, source.id],
        )? as u64;

        // 7. Remove identical duplicate overrides on source, delete source from `assets`,
        //    then insert permanent alias into `asset_redirects` (`protect_current` enforces order).
        tx.execute(
            "DELETE FROM metadata_overrides WHERE asset_id = ?1",
            params![source.id],
        )?;
        tx.execute("DELETE FROM assets WHERE id = ?1", params![source.id])?;
        tx.execute(
            "INSERT INTO asset_redirects (old_id, public_id, asset_id, snapshot_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![source.id, source.public_id, target.id, snapshot_json],
        )?;

        let mut offset_conflicts = Vec::new();
        if contents_moved > 0 {
            let (_, _, conflict) = recompute_asset_metadata_in_tx(tx, target.id, true)?;
            if let Some(c) = conflict {
                offset_conflicts.push(c);
            }
        }

        let new_gen = bump_v11_catalog_generation(tx)?;
        Ok(MergeAssetReport {
            source_asset_id: source.id,
            source_public_id: source.public_id,
            target_asset_id: target.id,
            target_public_id: target.public_id,
            contents_moved,
            redirects_repointed,
            offset_conflicts,
            new_catalog_generation: new_gen,
        })
    }
}

fn load_asset_overrides(
    tx: &Transaction<'_>,
    asset_id: i64,
) -> DbResult<BTreeMap<(String, String), String>> {
    let mut stmt = tx.prepare(
        "SELECT field, origin, value_json FROM metadata_overrides WHERE asset_id = ?1",
    )?;
    let mut map = BTreeMap::new();
    let mut rows = stmt.query(params![asset_id])?;
    while let Some(row) = rows.next()? {
        map.insert((row.get(0)?, row.get(1)?), row.get(2)?);
    }
    Ok(map)
}

fn ensure_no_pending_journal_for_content(
    tx: &Transaction<'_>,
    content_id: i64,
    asset_id: i64,
) -> DbResult<()> {
    let pending_refs: i64 = tx.query_row(
        "SELECT COUNT(*) FROM journal_pending jp
         WHERE (jp.file_id IS NOT NULL AND jp.file_id IN (
                   SELECT id FROM files WHERE content_id = ?1 AND asset_id = ?2
               ))
            OR (jp.file_id IS NULL AND jp.asset_id = ?2)",
        params![content_id, asset_id],
        |r| r.get(0),
    )?;
    if pending_refs > 0 {
        return Err(DbError::InvalidInput(format!(
            "refusing membership change for content #{content_id} (asset #{asset_id}): {pending_refs} pending journal operation(s) still reference its confirmed file(s) or asset"
        )));
    }
    Ok(())
}

fn validate_boolean_flag_columns(tx: &Transaction<'_>, asset_id: i64) -> DbResult<()> {
    let row: Option<(i64, i64, i64)> = tx
        .query_row(
            "SELECT legacy_protected, is_favorite, hot_pinned FROM assets WHERE id = ?1",
            params![asset_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((legacy_protected, is_favorite, hot_pinned)) = row else {
        return Ok(());
    };
    for (col, val) in [
        ("legacy_protected", legacy_protected),
        ("is_favorite", is_favorite),
        ("hot_pinned", hot_pinned),
    ] {
        if val != 0 && val != 1 {
            return Err(DbError::InvalidInput(format!(
                "refusing merge for asset #{asset_id}: non-boolean integer value ({val}) in assets.{col} (expected 0 or 1)"
            )));
        }
    }
    Ok(())
}

fn validate_finite_real_fields(asset: &V11AssetRow) -> DbResult<()> {
    let real_fields: [(&str, Option<f64>); 8] = [
        ("focal_length_mm", asset.focal_length_mm),
        ("focal_length_35mm", asset.focal_length_35mm),
        ("f_number", asset.f_number),
        ("shutter_speed_s", asset.shutter_speed_s),
        ("exposure_bias", asset.exposure_bias),
        ("gps_lat", asset.gps_lat),
        ("gps_lon", asset.gps_lon),
        ("fps", asset.fps),
    ];
    for (col, val) in real_fields {
        if let Some(v) = val {
            if !v.is_finite() {
                return Err(DbError::InvalidInput(format!(
                    "refusing lossy snapshot for asset #{}: non-finite REAL value ({v}) in assets.{col} cannot be represented losslessly in snapshot_json",
                    asset.id
                )));
            }
        }
    }
    Ok(())
}

fn unlink_content_in_tx(tx: &Transaction<'_>, content_id: i64) -> DbResult<UnlinkContentReport> {
    let content_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM contents WHERE id = ?1)",
        params![content_id],
        |r| r.get(0),
    )?;
    if !content_exists {
        return Err(DbError::InvalidInput(format!(
            "unknown content #{content_id}"
        )));
    }
    let current_asset: Option<i64> = tx
        .query_row(
            "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
            params![content_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(old_asset_id) = current_asset else {
        let gen = read_and_validate_catalog_generation(tx)?;
        return Ok(UnlinkContentReport {
            content_id,
            previous_asset_id: None,
            files_unlinked: 0,
            retained_unlinked: 0,
            offset_conflicts: Vec::new(),
            new_catalog_generation: gen,
        });
    };

    ensure_no_pending_journal_for_content(tx, content_id, old_asset_id)?;

    // 1. Clear `chosen` first.
    tx.execute(
        "DELETE FROM chosen WHERE asset_id = ?1 AND content_id = ?2",
        params![old_asset_id, content_id],
    )?;
    // 2. NULL child `asset_id`s FIRST (required by NO ACTION composite FK).
    let files_unlinked = tx.execute(
        "UPDATE files SET asset_id = NULL WHERE content_id = ?1 AND asset_id = ?2",
        params![content_id, old_asset_id],
    )? as u64;
    let retained_unlinked = tx.execute(
        "UPDATE retained SET asset_id = NULL WHERE content_id = ?1 AND asset_id = ?2",
        params![content_id, old_asset_id],
    )? as u64;
    // 3. Delete membership row from `asset_contents`.
    tx.execute(
        "DELETE FROM asset_contents WHERE asset_id = ?1 AND content_id = ?2",
        params![old_asset_id, content_id],
    )?;
    // 4. Recompute representative and effective search columns for the affected Asset.
    let (_, _, conflict) = recompute_asset_metadata_in_tx(tx, old_asset_id, true)?;
    let offset_conflicts = conflict.into_iter().collect();
    let new_gen = bump_v11_catalog_generation(tx)?;
    Ok(UnlinkContentReport {
        content_id,
        previous_asset_id: Some(old_asset_id),
        files_unlinked,
        retained_unlinked,
        offset_conflicts,
        new_catalog_generation: new_gen,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::config::StorageConfig;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    fn seed_storage(db: &V11Database, id: &str) -> i64 {
        let cfg = StorageConfig {
            id: id.to_string(),
            root: PathBuf::from(format!("/{id}")),
            media: MediaType::Nvme,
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
        db.upsert_storage_config(&cfg, false).unwrap()
    }

    fn seed_content(db: &V11Database, hash_hex: &str) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, 1024, 'image', 'jpeg', 1000)",
                params![hash_hex],
            )
            .unwrap();
        let cid = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO content_metadata (content_id, extractor, extracted_at)
                 VALUES (?1, 'native', 1000)",
                params![cid],
            )
            .unwrap();
        cid
    }

    fn seed_file(
        db: &V11Database,
        storage_key: i64,
        rel_path: &str,
        content_id: i64,
        asset_id: Option<i64>,
    ) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 )
                 VALUES (?1, ?2, 'a.jpg', 'a', '.jpg', 1024, 1000, ?3, ?4, 'original', 'present', 1000, 1000)",
                params![storage_key, rel_path, content_id, asset_id],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    fn seed_retained(
        db: &V11Database,
        event_id: i64,
        storage_key: i64,
        held_path: &str,
        content_id: i64,
        asset_id: Option<i64>,
    ) {
        db.conn()
            .execute(
                "INSERT INTO retention_history (
                    event_id, kind, legacy_id, storage, original_path, original_role,
                    held_path, hash_algo, hash_hex, bytes, reason, entered
                 )
                 VALUES (?1, 'trash', ?1, 's1', 'orig.jpg', 'original', ?2, 'blake3', 'hh', 1024, 'test', 1000)",
                params![event_id, held_path],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO retained (event_id, storage_key, held_path, asset_id, content_id, restore_role)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'original')",
                params![event_id, storage_key, held_path, asset_id, content_id],
            )
            .unwrap();
    }

    #[test]
    fn multi_copy_cascade_single_unlink_refused_full_unlink_and_remerge() {
        let db = V11Database::create_in_memory().unwrap();
        let sk1 = seed_storage(&db, "hot_1");
        let sk2 = seed_storage(&db, "backup_1");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let c1 = seed_content(&db, "aaaa1111");

        // Assign c1 -> a1, bind 2 file copies + 1 retained copy + 1 undetermined (NULL) file.
        db.assign_content_to_asset(c1, a1.id).unwrap();
        let f1 = seed_file(&db, sk1, "2026/a.jpg", c1, Some(a1.id));
        let f2 = seed_file(&db, sk2, "2026/a.jpg", c1, Some(a1.id));
        let f_undetermined = seed_file(&db, sk1, "2026/unlinked.jpg", c1, None);
        seed_retained(&db, 1, sk1, ".trash/a.jpg", c1, Some(a1.id));
        // D5 automatically populates `chosen` when c1 is assigned to a1.
        assert_eq!(db.get_chosen_content(a1.id).unwrap(), Some(c1));

        // 1. Two-parent conflict rejected: cannot bind f_undetermined to a2 while c1 belongs to a1.
        assert!(db.bind_file_to_asset(f_undetermined, a2.id).is_err());

        // 2. Single-copy unlink MUST be refused while multiple confirmed copies exist.
        let err = db.unlink_single_file_copy(f1).unwrap_err();
        assert!(err.to_string().contains("refusing single-copy unlink"));

        // 3. Moving c1 -> a2 clears `chosen` and cascades atomically to ALL confirmed copies + retained,
        //    while leaving the undetermined (NULL) copy untouched.
        let gen_before = db.catalog_generation().unwrap();
        let mv = db.assign_content_to_asset(c1, a2.id).unwrap();
        assert_eq!(mv.previous_asset_id, Some(a1.id));
        assert_eq!(mv.target_asset_id, a2.id);
        assert_eq!(mv.files_cascaded, 2);
        assert_eq!(mv.retained_cascaded, 1);
        assert_eq!(mv.new_catalog_generation, gen_before + 1);

        let f1_a: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM files WHERE id = ?1", [f1], |r| r.get(0))
            .unwrap();
        let f2_a: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM files WHERE id = ?1", [f2], |r| r.get(0))
            .unwrap();
        let f_und_a: Option<i64> = db
            .conn()
            .query_row(
                "SELECT asset_id FROM files WHERE id = ?1",
                [f_undetermined],
                |r| r.get(0),
            )
            .unwrap();
        let ret_a: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM retained WHERE event_id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(f1_a, Some(a2.id));
        assert_eq!(f2_a, Some(a2.id));
        assert_eq!(f_und_a, None);
        assert_eq!(ret_a, Some(a2.id));

        // 4. Full unlink detaches all copies cleanly (child asset_ids NULLed before deleting asset_contents).
        let unlinked = db.unlink_content_all_copies(c1).unwrap();
        assert_eq!(unlinked.previous_asset_id, Some(a2.id));
        assert_eq!(unlinked.files_unlinked, 2);
        assert_eq!(unlinked.retained_unlinked, 1);
        assert_eq!(db.get_content_asset(c1).unwrap(), None);

        // 5. Re-merge: bind f1 and f2 back to a1 -> succeeds cleanly.
        db.bind_file_to_asset(f1, a1.id).unwrap();
        db.bind_file_to_asset(f2, a1.id).unwrap();
        assert_eq!(db.get_content_asset(c1).unwrap(), Some(a1.id));
        assert!(db.foreign_key_check().unwrap().is_empty());
    }

    #[test]
    fn merge_alias_chains_cycle_rejection_reissue_prevention_and_no_double_count_for_17_sources() {
        let db = V11Database::create_in_memory().unwrap();
        let sk1 = seed_storage(&db, "hot_1");

        // Create 1 final target + 17 source assets (matching B10-3 17 merged sources case).
        let target = db
            .create_asset(&CreateAssetInput {
                public_id: Some("pub-target".into()),
                rating: 5,
                pick_status: Some("pick".into()),
                is_favorite: true,
                hot_pinned: true,
                ..Default::default()
            })
            .unwrap();

        let mut sources = Vec::new();
        for i in 1..=17 {
            let src = db
                .create_asset(&CreateAssetInput {
                    public_id: Some(format!("pub-src-{i:02}")),
                    ..Default::default()
                })
                .unwrap();
            let cid = seed_content(&db, &format!("hash-{i:02}"));
            db.assign_content_to_asset(cid, src.id).unwrap();
            seed_file(&db, sk1, &format!("2026/f_{i:02}.mp4"), cid, Some(src.id));
            sources.push((src, cid));
        }
        assert_eq!(db.count_live_assets().unwrap(), 18);

        // Chain test: merge src_01 -> src_02 first, then merge src_02 -> target!
        let m1 = db.merge_assets(sources[0].0.id, sources[1].0.id).unwrap();
        assert_eq!(m1.contents_moved, 1);
        assert_eq!(m1.redirects_repointed, 0);

        let m2 = db.merge_assets(sources[1].0.id, target.id).unwrap();
        assert_eq!(m2.contents_moved, 2);
        assert_eq!(m2.redirects_repointed, 1, "existing alias must flatten onto final target");

        // Merge remaining 15 sources into target.
        for (src, _) in &sources[2..] {
            db.merge_assets(src.id, target.id).unwrap();
        }

        // 1. Live asset count and list MUST be 1 (zero double-counting of the 17 aliases!).
        assert_eq!(db.count_live_assets().unwrap(), 1);
        assert_eq!(db.list_live_assets().unwrap().len(), 1);
        assert_eq!(db.list_redirects_for_asset(target.id).unwrap().len(), 17);
        assert_eq!(db.list_asset_contents(target.id).unwrap().len(), 17);

        // 2. Every old public_id AND old internal ID resolves directly to `target` with preserved snapshot.
        for (src, _) in &sources {
            let by_pub = db
                .resolve_asset_by_public_id(&src.public_id)
                .unwrap()
                .unwrap();
            assert_eq!(by_pub.asset.id, target.id);
            assert_eq!(by_pub.asset.public_id, "pub-target");
            let redir = by_pub.via_redirect.unwrap();
            assert_eq!(redir.old_id, src.id);
            assert_eq!(redir.asset_id, target.id);
            let snap: V11AssetRow = serde_json::from_str(&redir.snapshot_json).unwrap();
            assert_eq!(snap.id, src.id);
            assert_eq!(snap.public_id, src.public_id);

            let by_id = db.resolve_asset_by_id(src.id).unwrap().unwrap();
            assert_eq!(by_id.asset.id, target.id);
        }

        // 3. Self-merge (cycle) and re-merging an already-redirected source are rejected.
        assert!(db.merge_assets(target.id, target.id).is_err());
        assert!(db.merge_assets(sources[0].0.id, target.id).is_err());
        assert!(db.merge_assets(target.id, sources[0].0.id).is_err());

        // 4. Reusing a retired public_id or old_id is rejected by `protect_alias` trigger.
        assert!(db
            .create_asset(&CreateAssetInput {
                public_id: Some("pub-src-01".into()),
                ..Default::default()
            })
            .is_err());

        // 5. Permanent alias deletion and identity mutation are rejected by triggers.
        assert!(db
            .conn()
            .execute("DELETE FROM asset_redirects WHERE old_id = ?1", [sources[0].0.id])
            .is_err());
        assert!(db
            .conn()
            .execute(
                "UPDATE assets SET public_id = 'mutated' WHERE id = ?1",
                [target.id]
            )
            .is_err());
        assert!(db.foreign_key_check().unwrap().is_empty());
    }

    #[test]
    fn merge_stops_on_rating_pick_favorite_pinned_override_and_pending_journal_conflicts() {
        let db = V11Database::create_in_memory().unwrap();
        let target = db
            .create_asset(&CreateAssetInput {
                rating: 4,
                pick_status: Some("pick".into()),
                is_favorite: false,
                hot_pinned: false,
                ..Default::default()
            })
            .unwrap();

        // Rating conflict (source=3 vs target=4)
        let src_rating = db
            .create_asset(&CreateAssetInput {
                rating: 3,
                ..Default::default()
            })
            .unwrap();
        assert!(db
            .merge_assets(src_rating.id, target.id)
            .unwrap_err()
            .to_string()
            .contains("rating conflict"));

        // Pick status conflict (source='reject' vs target='pick')
        let src_pick = db
            .create_asset(&CreateAssetInput {
                pick_status: Some("reject".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(db
            .merge_assets(src_pick.id, target.id)
            .unwrap_err()
            .to_string()
            .contains("pick_status conflict"));

        // Favorite conflict (source=true vs target=false)
        let src_fav = db
            .create_asset(&CreateAssetInput {
                is_favorite: true,
                ..Default::default()
            })
            .unwrap();
        assert!(db
            .merge_assets(src_fav.id, target.id)
            .unwrap_err()
            .to_string()
            .contains("is_favorite conflict"));

        // Hot-pinned conflict (source=true vs target=false)
        let src_pin = db
            .create_asset(&CreateAssetInput {
                hot_pinned: true,
                ..Default::default()
            })
            .unwrap();
        assert!(db
            .merge_assets(src_pin.id, target.id)
            .unwrap_err()
            .to_string()
            .contains("hot_pinned conflict"));

        // Metadata override conflict
        let src_ov = db.create_asset(&CreateAssetInput::default()).unwrap();
        db.conn()
            .execute(
                "INSERT INTO metadata_overrides (asset_id, field, origin, value_json, updated_at)
                 VALUES (?1, 'lens_model', 'user', '\"RF 50mm\"', 1000)",
                params![src_ov.id],
            )
            .unwrap();
        assert!(db
            .merge_assets(src_ov.id, target.id)
            .unwrap_err()
            .to_string()
            .contains("metadata_overrides conflict"));

        // Pending journal reference blocks merge
        let src_j = db.create_asset(&CreateAssetInput::default()).unwrap();
        db.conn()
            .execute(
                "INSERT INTO journal_history (op_group_id, op_type, state, asset_id, created_at, updated_at)
                 VALUES ('g1', 'move', 'planned', ?1, 1000, 1000)",
                params![src_j.id],
            )
            .unwrap();
        let jid = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO journal_pending (id, asset_id) VALUES (?1, ?2)",
                params![jid, src_j.id],
            )
            .unwrap();
        assert!(db
            .merge_assets(src_j.id, target.id)
            .unwrap_err()
            .to_string()
            .contains("pending journal"));

        // All conflicting sources must still be alive (rolled back cleanly).
        assert_eq!(db.count_live_assets().unwrap(), 7);
        assert!(db.list_redirects_for_asset(target.id).unwrap().is_empty());
    }

    #[test]
    fn mid_transaction_failure_rolls_back_all_copies_unchanged() {
        let db = V11Database::create_in_memory().unwrap();
        let sk1 = seed_storage(&db, "hot_1");
        let sk2 = seed_storage(&db, "backup_1");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let c1 = seed_content(&db, "cccc3333");

        db.assign_content_to_asset(c1, a1.id).unwrap();
        let f1 = seed_file(&db, sk1, "2026/c.jpg", c1, Some(a1.id));
        let f2 = seed_file(&db, sk2, "2026/c.jpg", c1, Some(a1.id));

        // Inject a temporary trigger that aborts when catalog_meta is updated (last step of tx).
        db.conn()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_gen_bump BEFORE UPDATE ON catalog_meta
                 BEGIN SELECT RAISE(ABORT, 'simulated mid-tx failure'); END;",
            )
            .unwrap();

        assert!(db.assign_content_to_asset(c1, a2.id).is_err());

        // Verify ALL copies AND asset_contents rolled back to a1 unchanged!
        assert_eq!(db.get_content_asset(c1).unwrap(), Some(a1.id));
        for fid in [f1, f2] {
            let aid: Option<i64> = db
                .conn()
                .query_row("SELECT asset_id FROM files WHERE id = ?1", [fid], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(aid, Some(a1.id), "file #{fid} was not rolled back");
        }
    }

    #[test]
    fn review_item1_pending_journal_blocks_move_unlink_and_file_only_merge_until_completed() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");
        let a = db.create_asset(&CreateAssetInput::default()).unwrap();
        let b = db.create_asset(&CreateAssetInput::default()).unwrap();
        let c = seed_content(&db, "pend1111");

        db.assign_content_to_asset(c, a.id).unwrap();
        let f = seed_file(&db, sk, "2026/pending.jpg", c, Some(a.id));
        // `assign_content_to_asset` automatically sets `chosen` to c; verify it stays intact on refusal.
        assert_eq!(db.get_chosen_content(a.id).unwrap(), Some(c));

        // Register a planned move in journal_history + journal_pending (asset_id=A, file_id=F).
        db.conn()
            .execute(
                "INSERT INTO journal_history (op_group_id, op_type, state, asset_id, file_id, created_at, updated_at)
                 VALUES ('g-move', 'move', 'planned', ?1, ?2, 1000, 1000)",
                params![a.id, f],
            )
            .unwrap();
        let jid1 = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO journal_pending (id, asset_id, file_id) VALUES (?1, ?2, ?3)",
                params![jid1, a.id, f],
            )
            .unwrap();

        let gen_before = db.catalog_generation().unwrap();

        // Both move and unlink MUST be refused while pending journal references F.
        assert!(db
            .assign_content_to_asset(c, b.id)
            .unwrap_err()
            .to_string()
            .contains("pending journal"));
        assert!(db
            .unlink_content_all_copies(c)
            .unwrap_err()
            .to_string()
            .contains("pending journal"));
        assert!(db
            .unlink_single_file_copy(f)
            .unwrap_err()
            .to_string()
            .contains("pending journal"));

        // Membership, file asset_id, chosen, and catalog_generation must all be unchanged.
        assert_eq!(db.get_content_asset(c).unwrap(), Some(a.id));
        let f_asset: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM files WHERE id = ?1", [f], |r| r.get(0))
            .unwrap();
        assert_eq!(f_asset, Some(a.id));
        let chosen_c: Option<i64> = db
            .conn()
            .query_row("SELECT content_id FROM chosen WHERE asset_id = ?1", [a.id], |r| {
                r.get(0)
            })
            .optional()
            .unwrap();
        assert_eq!(chosen_c, Some(c));
        assert_eq!(db.catalog_generation().unwrap(), gen_before);

        // Replace with a file_id-ONLY pending row (asset_id IS NULL): merge_assets MUST also refuse.
        db.conn()
            .execute(
                "UPDATE journal_pending SET asset_id = NULL WHERE id = ?1",
                params![jid1],
            )
            .unwrap();
        assert!(db
            .merge_assets(a.id, b.id)
            .unwrap_err()
            .to_string()
            .contains("pending journal"));
        assert_eq!(db.count_live_assets().unwrap(), 2);
        assert_eq!(db.get_content_asset(c).unwrap(), Some(a.id));
        assert_eq!(db.catalog_generation().unwrap(), gen_before);

        // Complete the pending operation (terminal transition removes journal_pending row).
        db.conn()
            .execute("DELETE FROM journal_pending WHERE id = ?1", params![jid1])
            .unwrap();
        db.conn()
            .execute(
                "UPDATE journal_history SET state = 'committed', updated_at = 2000 WHERE id = ?1",
                params![jid1],
            )
            .unwrap();

        // Retrying move, unlink, and merge now succeeds cleanly!
        let moved = db.assign_content_to_asset(c, b.id).unwrap();
        assert_eq!(moved.files_cascaded, 1);
        assert_eq!(db.get_content_asset(c).unwrap(), Some(b.id));

        let unlinked = db.unlink_content_all_copies(c).unwrap();
        assert_eq!(unlinked.files_unlinked, 1);
        assert_eq!(db.get_content_asset(c).unwrap(), None);

        let merged = db.merge_assets(a.id, b.id).unwrap();
        assert_eq!(merged.target_asset_id, b.id);
        assert_eq!(db.count_live_assets().unwrap(), 1);
    }

    #[test]
    fn review_item2_create_asset_enforces_d3b_subsec_and_offset_validation() {
        let db = V11Database::create_in_memory().unwrap();
        let gen_before = db.catalog_generation().unwrap();

        // Empty string, non-digits, whitespace, and >=10 digits MUST be rejected before INSERT.
        for bad_subsec in ["", "12a", " 07", "07 ", "1234567890"] {
            let err = db
                .create_asset(&CreateAssetInput {
                    captured_at: Some("2026-06-01T12:00:00".into()),
                    captured_subsec: Some(bad_subsec.into()),
                    ..Default::default()
                })
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("captured_subsec"),
                "expected captured_subsec error for '{bad_subsec}', got: {err}"
            );
        }

        // Out-of-range offset MUST also be rejected before INSERT.
        let err = db
            .create_asset(&CreateAssetInput {
                captured_offset_minutes: Some(1440),
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("captured_offset_minutes"), "got: {err}");

        // Live asset count and catalog_generation must be unchanged after all rejections.
        assert_eq!(db.count_live_assets().unwrap(), 0);
        assert_eq!(db.catalog_generation().unwrap(), gen_before);

        // Valid leading-zero subsec and explicit UTC 0 offset MUST be preserved verbatim.
        let ok_asset = db
            .create_asset(&CreateAssetInput {
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some("007".into()),
                captured_offset_minutes: Some(0),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ok_asset.captured_subsec.as_deref(), Some("007"));
        assert_eq!(ok_asset.captured_offset_minutes, Some(0));
        assert_eq!(db.count_live_assets().unwrap(), 1);
        assert_eq!(db.catalog_generation().unwrap(), gen_before + 1);
    }

    #[test]
    fn review_item3_merge_rejects_non_finite_real_values_before_snapshot() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");
        let src = db.create_asset(&CreateAssetInput::default()).unwrap();
        let dst = db.create_asset(&CreateAssetInput::default()).unwrap();
        let c = seed_content(&db, "inf99999");
        db.assign_content_to_asset(c, src.id).unwrap();
        let f = seed_file(&db, sk, "2026/inf.jpg", c, Some(src.id));

        // Inject non-finite f64::INFINITY into assets.gps_lat (simulating corrupt/abnormal REAL).
        db.conn()
            .execute(
                "UPDATE assets SET gps_lat = ?1 WHERE id = ?2",
                params![f64::INFINITY, src.id],
            )
            .unwrap();

        let gen_before = db.catalog_generation().unwrap();
        let err = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
        assert!(
            err.contains("gps_lat") && err.contains(&format!("#{}", src.id)),
            "error must report column name and asset id, got: {err}"
        );

        // Also test NEG_INFINITY on another REAL column (focal_length_mm).
        db.conn()
            .execute(
                "UPDATE assets SET gps_lat = NULL, focal_length_mm = ?1 WHERE id = ?2",
                params![f64::NEG_INFINITY, src.id],
            )
            .unwrap();
        let err2 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
        assert!(
            err2.contains("focal_length_mm") && err2.contains(&format!("#{}", src.id)),
            "error must report column name and asset id, got: {err2}"
        );

        // Source row, membership, file asset_id, redirects, and catalog_generation must be unchanged.
        assert_eq!(db.count_live_assets().unwrap(), 2);
        assert!(db.resolve_asset_by_id(src.id).unwrap().unwrap().via_redirect.is_none());
        assert_eq!(db.get_content_asset(c).unwrap(), Some(src.id));
        let f_asset: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM files WHERE id = ?1", [f], |r| r.get(0))
            .unwrap();
        assert_eq!(f_asset, Some(src.id));
        assert!(db.list_redirects_for_asset(dst.id).unwrap().is_empty());
        assert_eq!(db.catalog_generation().unwrap(), gen_before);
    }

    #[test]
    fn rereview_merge_rejects_non_boolean_flag_values_on_source_or_target() {
        let db = V11Database::create_in_memory().unwrap();
        let sk = seed_storage(&db, "hot_1");
        let src = db
            .create_asset(&CreateAssetInput {
                is_favorite: true,
                hot_pinned: true,
                ..Default::default()
            })
            .unwrap();
        let dst = db
            .create_asset(&CreateAssetInput {
                is_favorite: true,
                hot_pinned: true,
                ..Default::default()
            })
            .unwrap();
        let c = seed_content(&db, "flag7777");
        db.assign_content_to_asset(c, src.id).unwrap();
        let f = seed_file(&db, sk, "2026/flag.jpg", c, Some(src.id));

        let gen_before = db.catalog_generation().unwrap();

        // 1. Source is_favorite = 2 alone
        db.conn()
            .execute(
                "UPDATE assets SET is_favorite = 2, hot_pinned = 1 WHERE id = ?1",
                params![src.id],
            )
            .unwrap();
        let err1 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
        assert!(
            err1.contains(&format!("#{}", src.id))
                && err1.contains("is_favorite")
                && err1.contains("2"),
            "unexpected error: {err1}"
        );

        // 2. Source hot_pinned = -1 alone
        db.conn()
            .execute(
                "UPDATE assets SET is_favorite = 1, hot_pinned = -1 WHERE id = ?1",
                params![src.id],
            )
            .unwrap();
        let err2 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
        assert!(
            err2.contains(&format!("#{}", src.id))
                && err2.contains("hot_pinned")
                && err2.contains("-1"),
            "unexpected error: {err2}"
        );

        // Restore source to valid 0/1, then corrupt target individually.
        db.conn()
            .execute(
                "UPDATE assets SET is_favorite = 1, hot_pinned = 1 WHERE id = ?1",
                params![src.id],
            )
            .unwrap();

        // 3. Target is_favorite = 2 alone
        db.conn()
            .execute(
                "UPDATE assets SET is_favorite = 2, hot_pinned = 1 WHERE id = ?1",
                params![dst.id],
            )
            .unwrap();
        let err3 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
        assert!(
            err3.contains(&format!("#{}", dst.id))
                && err3.contains("is_favorite")
                && err3.contains("2"),
            "unexpected error: {err3}"
        );

        // 4. Target hot_pinned = -1 alone
        db.conn()
            .execute(
                "UPDATE assets SET is_favorite = 1, hot_pinned = -1 WHERE id = ?1",
                params![dst.id],
            )
            .unwrap();
        let err4 = db.merge_assets(src.id, dst.id).unwrap_err().to_string();
        assert!(
            err4.contains(&format!("#{}", dst.id))
                && err4.contains("hot_pinned")
                && err4.contains("-1"),
            "unexpected error: {err4}"
        );

        // Verify source row, membership, file asset_id, redirects, and catalog_generation are unchanged.
        assert_eq!(db.count_live_assets().unwrap(), 2);
        assert!(db
            .resolve_asset_by_id(src.id)
            .unwrap()
            .unwrap()
            .via_redirect
            .is_none());
        assert_eq!(db.get_content_asset(c).unwrap(), Some(src.id));
        let f_asset: Option<i64> = db
            .conn()
            .query_row("SELECT asset_id FROM files WHERE id = ?1", [f], |r| r.get(0))
            .unwrap();
        assert_eq!(f_asset, Some(src.id));
        assert!(db.list_redirects_for_asset(dst.id).unwrap().is_empty());
        assert_eq!(db.catalog_generation().unwrap(), gen_before);
    }
}
