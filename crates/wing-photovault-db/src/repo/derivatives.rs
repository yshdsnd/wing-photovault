use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnlinkAffectedFile {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub role: String,
    pub presence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnlinkDerivativePlan {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub old_asset_id: i64,
    pub content_id: Option<i64>,
    pub affected_files: Vec<UnlinkAffectedFile>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnlinkDerivativeResult {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub old_asset_id: i64,
    pub new_asset_id: i64,
    pub affected_files: Vec<UnlinkAffectedFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DerivativeConfidence {
    Low,
    Medium,
    High,
}

impl DerivativeConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Medium => "MED ",
            Self::Low => "LOW ",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" | "h" => Some(Self::High),
            "medium" | "med" | "m" => Some(Self::Medium),
            "low" | "l" => Some(Self::Low),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DerivativeLinkOptions {
    /// Preview matches without modifying the database.
    pub dry_run: bool,
    /// Optional filter restricting candidate derivative JPEGs to a single storage ID
    /// (original RAW/JPEG targets are still searched across all storages).
    pub storage_id: Option<String>,
    /// Optional boundary-aware relative path exact/folder-prefix filter against candidate derivative `rel_path`
    /// (e.g. `2017/` matches `2017/a.jpg` but not `old/2017/b.jpg`).
    pub path_prefix: Option<String>,
    /// Optional case-insensitive substring or glob (`*`, `?`) filter against candidate derivative `rel_path`
    /// (original RAW/JPEG targets are still searched across all paths).
    pub path_contains: Option<String>,
    /// Optional case-insensitive regex filter against candidate derivative `rel_path`.
    pub path_regex: Option<String>,
    /// Also link retouched/resized JPEG derivatives to original JPEG-only assets (when no RAW exists).
    pub include_jpeg_to_jpeg: bool,
    /// Also link transcoded/exported video derivatives (e.g. `.mp4`) to original video assets (e.g. `.MOV`/`.AVI`).
    pub include_video_to_video: bool,
    /// Minimum confidence level required to link/include a match (`Low` = all).
    pub min_confidence: DerivativeConfidence,
    /// Optional exact confidence filter (e.g., inspect or apply only `low` or `medium` matches).
    pub exact_confidence: Option<DerivativeConfidence>,
    /// Optional case-insensitive substring filter against the formatted evidence string
    /// (e.g. `j2j:`, `ts+model+stem+exposure`, `no-serial`).
    pub evidence_contains: Option<String>,
    /// Optional inclusive capture-date lower bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp).
    pub captured_from: Option<String>,
    /// Optional inclusive capture-date upper bound (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or ISO timestamp).
    pub captured_to: Option<String>,
}

impl Default for DerivativeLinkOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            storage_id: None,
            path_prefix: None,
            path_contains: None,
            path_regex: None,
            include_jpeg_to_jpeg: true,
            include_video_to_video: true,
            min_confidence: DerivativeConfidence::Low,
            exact_confidence: None,
            evidence_contains: None,
            captured_from: None,
            captured_to: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DerivativeMatchRow {
    pub derivative_asset_id: i64,
    pub target_asset_id: i64,
    pub derivative_file_ids: Vec<i64>,
    pub derivative_path: String,
    pub target_path: String,
    pub captured_at: String,
    pub match_reason: String,
    pub confidence: DerivativeConfidence,
    pub evidence: String,
    pub matched_signals: Vec<String>,
    pub missing_signals: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DerivativeAmbiguousRow {
    pub derivative_asset_id: i64,
    pub derivative_path: String,
    pub captured_at: String,
    pub candidate_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DerivativeLinkReport {
    pub dry_run: bool,
    pub scanned_jpeg_assets: u64,
    #[serde(default)]
    pub scanned_video_assets: u64,
    pub linked_assets: u64,
    pub linked_files: u64,
    pub by_confidence: BTreeMap<String, u64>,
    pub by_evidence: BTreeMap<String, u64>,
    pub by_reason: BTreeMap<String, u64>,
    pub filtered_by_confidence: u64,
    pub filtered_by_evidence: u64,
    pub ambiguous_skipped: u64,
    pub matches: Vec<DerivativeMatchRow>,
    pub ambiguous_samples: Vec<DerivativeAmbiguousRow>,
}


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
    /// Read-only planner for linking retouched/exported JPEG derivatives to their original
    /// logical Asset (cross-storage, preserving original Asset ID, Fail Closed on ambiguity).
    ///
    /// Rules:
    /// - Hard compatibility filters (any conflict disqualifies a candidate):
    ///   - Exact identical non-empty `captured_at` (year 1970..=2999).
    ///   - If both sides have `camera_model`, they must match (case-insensitive).
    ///     If the exported JPEG stripped EXIF camera info (`None`), it stays eligible.
    ///   - If both sides have `camera_serial`, they must match ignoring leading `'0'`s.
    ///   - If both sides have `captured_subsec`, they must match ignoring trailing `'0'`s.
    /// - Phase 1 (JPEG-only -> RAW-backed Original Asset), deterministic cascade:
    ///   1. `timestamp+stem`: exactly 1 compatible RAW whose stem matches/is contained cleanly in JPEG stem.
    ///   2. `timestamp+subsec`: JPEG has `captured_subsec` and exactly 1 compatible RAW matches it.
    ///   3. `timestamp_unique`: exactly 1 compatible RAW exists in the entire catalog at that second.
    ///   4. `timestamp+exposure`: burst tie-breaker requiring exact match on focal/f-number/shutter/ISO.
    ///   5. Otherwise skipped as `ambiguous_skipped` (never guesses).
    /// - Phase 2 (optional, `include_jpeg_to_jpeg`): remaining JPEG-only -> JPEG-only Asset at the same
    ///   `captured_at` when compatible AND stem-related, preferring curated / non-derivative / higher-res anchor.
    pub fn plan_derivative_jpegs(
        &self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        plan_derivatives(&self.conn, "SELECT f.id, f.asset_id, f.storage_id, f.rel_path, f.file_stem,
                        COALESCE(c.format, ''), COALESCE(c.media_kind, ''), f.byte_size
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role != 'sidecar'",opts)
    }

    /// Preview unlinking a linked derivative (`role = 'exported'`) into a new independent logical Asset.
    ///
    /// Fail Closed: when multiple copies of the same `content_id` belong to the current Asset and
    /// `all_copies` is `false`, refuses single-file unlinking and lists all affected copies so a
    /// single content is never split across multiple Assets.
    pub fn plan_unlink_derivative(
        &self,
        file_id: i64,
        all_copies: bool,
    ) -> DbResult<UnlinkDerivativePlan> {
        resolve_unlink_derivative_plan(&self.conn, file_id, all_copies)
    }

    /// Unlink a previously linked derivative (`role = 'exported'`) back into its own independent
    /// logical Asset without touching disk.
    ///
    /// When multiple copies share the same `content_id` on the current Asset, pass `all_copies = true`
    /// to move all copies of that content atomically in one transaction (leaving other contents such as
    /// original `.MOV` / `.THM` untouched on the old Asset). When `all_copies = false`, multi-copy
    /// unlinking is refused (Fail Closed) with a list of all affected copies.
    pub fn unlink_derivative_file_with_scope(
        &mut self,
        file_id: i64,
        all_copies: bool,
    ) -> DbResult<UnlinkDerivativeResult> {
        struct SeedMetaRow {
            captured_at: Option<String>,
            captured_subsec: Option<String>,
            camera_make: Option<String>,
            camera_model: Option<String>,
            camera_serial: Option<String>,
            lens_model_raw: Option<String>,
            lens_model: Option<String>,
            focal_length_mm: Option<f64>,
            focal_length_35mm: Option<f64>,
            f_number: Option<f64>,
            shutter_speed_str: Option<String>,
            iso: Option<i64>,
            width: Option<i64>,
            height: Option<i64>,
            duration_ms: Option<i64>,
            fps: Option<f64>,
        }

        let tx = self.conn.transaction()?;
        let plan = resolve_unlink_derivative_plan(&tx, file_id, all_copies)?;

        let now = Utc::now().to_rfc3339();
        let new_public_id = Uuid::now_v7().to_string();

        // Seed the new independent asset from content_metadata when available
        let meta_row = if let Some(cid) = plan.content_id {
            tx.query_row(
                "SELECT captured_at, captured_subsec, camera_make, camera_model, camera_serial,
                        lens_model_raw, lens_model, focal_length_mm, focal_length_35mm, f_number,
                        shutter_speed_str, iso, width, height, duration_ms, fps
                 FROM content_metadata
                 WHERE content_id = ?1
                 LIMIT 1",
                params![cid],
                |r| {
                    Ok(SeedMetaRow {
                        captured_at: r.get(0)?,
                        captured_subsec: r.get(1)?,
                        camera_make: r.get(2)?,
                        camera_model: r.get(3)?,
                        camera_serial: r.get(4)?,
                        lens_model_raw: r.get(5)?,
                        lens_model: r.get(6)?,
                        focal_length_mm: r.get(7)?,
                        focal_length_35mm: r.get(8)?,
                        f_number: r.get(9)?,
                        shutter_speed_str: r.get(10)?,
                        iso: r.get(11)?,
                        width: r.get(12)?,
                        height: r.get(13)?,
                        duration_ms: r.get(14)?,
                        fps: r.get(15)?,
                    })
                },
            )
            .optional()?
        } else {
            None
        };

        if let Some(m) = meta_row {
            tx.execute(
                "INSERT INTO assets (
                    public_id, captured_at, captured_subsec, camera_make, camera_model, camera_serial,
                    lens_model_raw, lens_model, focal_length_mm, focal_length_35mm, f_number,
                    shutter_speed_str, iso, width, height, duration_ms, fps, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)",
                params![
                    new_public_id,
                    m.captured_at,
                    m.captured_subsec,
                    m.camera_make,
                    m.camera_model,
                    m.camera_serial,
                    m.lens_model_raw,
                    m.lens_model,
                    m.focal_length_mm,
                    m.focal_length_35mm,
                    m.f_number,
                    m.shutter_speed_str,
                    m.iso,
                    m.width,
                    m.height,
                    m.duration_ms,
                    m.fps,
                    now
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO assets (public_id, created_at, updated_at) VALUES (?1, ?2, ?2)",
                params![new_public_id, now],
            )?;
        }
        let new_asset_id = tx.last_insert_rowid();

        {
            let mut upd = tx.prepare_cached(
                "UPDATE files
                 SET asset_id = ?1,
                     role = CASE
                         WHEN role = 'exported' AND (SELECT tier FROM storages WHERE id = files.storage_id) = 'backup' THEN 'backup'
                         WHEN role = 'exported' THEN 'original'
                         ELSE role
                     END,
                     updated_at = ?2
                 WHERE id = ?3",
            )?;
            for af in &plan.affected_files {
                upd.execute(params![new_asset_id, now, af.file_id])?;
            }
        }
        if let Some(cid) = plan.content_id {
            // Keep any trashed/quarantined copies of the same content aligned with the new Asset
            // and restore their active `orig_role` from `exported` back to `original`/`backup`.
            tx.execute(
                "UPDATE trash_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'trashed' AND orig_role = 'exported'
                              AND (SELECT tier FROM storages WHERE id = trash_records.orig_storage_id) = 'backup' THEN 'backup'
                         WHEN status = 'trashed' AND orig_role = 'exported' THEN 'original'
                         ELSE orig_role
                     END
                 WHERE content_id = ?2 AND asset_id = ?3",
                params![new_asset_id, cid, plan.old_asset_id],
            )?;
            tx.execute(
                "UPDATE quarantine_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'quarantined' AND orig_role = 'exported'
                              AND (SELECT tier FROM storages WHERE id = quarantine_records.orig_storage_id) = 'backup' THEN 'backup'
                         WHEN status = 'quarantined' AND orig_role = 'exported' THEN 'original'
                         ELSE orig_role
                     END
                 WHERE content_id = ?2 AND asset_id = ?3",
                params![new_asset_id, cid, plan.old_asset_id],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(UnlinkDerivativeResult {
            file_id: plan.file_id,
            storage_id: plan.storage_id,
            rel_path: plan.rel_path,
            old_asset_id: plan.old_asset_id,
            new_asset_id,
            affected_files: plan.affected_files,
        })
    }

    /// Unlink a single-copy linked derivative (`role = 'exported'`) back into its own independent
    /// logical Asset (`role = 'original'`) without touching disk.
    /// Refuses (Fail Closed) if multiple copies of the same content exist on the Asset.
    pub fn unlink_derivative_file(&mut self, file_id: i64) -> DbResult<(i64, i64, String, String)> {
        let res = self.unlink_derivative_file_with_scope(file_id, false)?;
        Ok((res.old_asset_id, res.new_asset_id, res.storage_id, res.rel_path))
    }

    /// Link retouched/exported JPEG derivatives to their parent original Assets in the DB.
    /// When `opts.dry_run` is `true`, no database writes are performed.
    /// Never modifies any file on disk; only updates logical `asset_id` and `files.role = 'exported'` in SQLite.
    pub fn link_derivative_jpegs(
        &mut self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        let report = self.plan_derivative_jpegs(opts)?;
        if opts.dry_run || report.matches.is_empty() {
            return Ok(report);
        }

        let now = Utc::now().to_rfc3339();
        let mut affected_storages: HashSet<String> = HashSet::new();
        let tx = self.conn.transaction()?;
        for m in &report.matches {
            {
                let mut st_stmt = tx.prepare_cached(
                    "SELECT DISTINCT storage_id FROM files WHERE asset_id IN (?1, ?2)",
                )?;
                let st_rows =
                    st_stmt.query_map(params![m.target_asset_id, m.derivative_asset_id], |r| {
                        r.get::<_, String>(0)
                    })?;
                for sr in st_rows {
                    affected_storages.insert(sr?);
                }
            }
            // Preserve original Asset metadata; only backfill NULL columns from the absorbed asset
            tx.execute(
                "UPDATE assets SET
                    captured_at = COALESCE(captured_at, (SELECT captured_at FROM assets WHERE id = ?2)),
                    captured_subsec = COALESCE(captured_subsec, (SELECT captured_subsec FROM assets WHERE id = ?2)),
                    camera_make = COALESCE(camera_make, (SELECT camera_make FROM assets WHERE id = ?2)),
                    camera_model = COALESCE(camera_model, (SELECT camera_model FROM assets WHERE id = ?2)),
                    camera_serial = COALESCE(camera_serial, (SELECT camera_serial FROM assets WHERE id = ?2)),
                    lens_model_raw = COALESCE(lens_model_raw, (SELECT lens_model_raw FROM assets WHERE id = ?2)),
                    lens_model = COALESCE(lens_model, (SELECT lens_model FROM assets WHERE id = ?2)),
                    focal_length_mm = COALESCE(focal_length_mm, (SELECT focal_length_mm FROM assets WHERE id = ?2)),
                    focal_length_35mm = COALESCE(focal_length_35mm, (SELECT focal_length_35mm FROM assets WHERE id = ?2)),
                    f_number = COALESCE(f_number, (SELECT f_number FROM assets WHERE id = ?2)),
                    shutter_speed_s = COALESCE(shutter_speed_s, (SELECT shutter_speed_s FROM assets WHERE id = ?2)),
                    shutter_speed_str = COALESCE(shutter_speed_str, (SELECT shutter_speed_str FROM assets WHERE id = ?2)),
                    iso = COALESCE(iso, (SELECT iso FROM assets WHERE id = ?2)),
                    exposure_bias = COALESCE(exposure_bias, (SELECT exposure_bias FROM assets WHERE id = ?2)),
                    width = COALESCE(width, (SELECT width FROM assets WHERE id = ?2)),
                    height = COALESCE(height, (SELECT height FROM assets WHERE id = ?2)),
                    orientation = COALESCE(orientation, (SELECT orientation FROM assets WHERE id = ?2)),
                    gps_lat = COALESCE(gps_lat, (SELECT gps_lat FROM assets WHERE id = ?2)),
                    gps_lon = COALESCE(gps_lon, (SELECT gps_lon FROM assets WHERE id = ?2)),
                    duration_ms = COALESCE(duration_ms, (SELECT duration_ms FROM assets WHERE id = ?2)),
                    fps = COALESCE(fps, (SELECT fps FROM assets WHERE id = ?2)),
                    updated_at = ?3
                 WHERE id = ?1",
                params![m.target_asset_id, m.derivative_asset_id, now],
            )?;

            // Re-point derivative files to target asset and mark active media rows `role = 'exported'`
            // while preserving sidecar and hidden/lifecycle roles (`trashed`, `quarantined`, `deleted`)
            // so pending trash/quarantine restores match `expected_hidden_role` cleanly.
            tx.execute(
                "UPDATE files
                 SET asset_id = ?1,
                     role = CASE
                         WHEN role IN ('sidecar', 'trashed', 'quarantined', 'deleted') THEN role
                         ELSE 'exported'
                     END,
                     updated_at = ?3
                 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id, now],
            )?;

            // Re-point audit journal, quarantine & trash records from absorbed derivative asset -> target asset.
            // Update active trash/quarantine `orig_role` to `'exported'` (except sidecars) so restoring them
            // matches their sibling linked derivative copies.
            tx.execute(
                "UPDATE operation_journal SET asset_id = ?1 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id],
            )?;
            tx.execute(
                "UPDATE quarantine_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'quarantined' AND orig_role != 'sidecar' THEN 'exported'
                         ELSE orig_role
                     END
                 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id],
            )?;
            tx.execute(
                "UPDATE trash_records
                 SET asset_id = ?1,
                     orig_role = CASE
                         WHEN status = 'trashed' AND orig_role != 'sidecar' THEN 'exported'
                         ELSE orig_role
                     END
                 WHERE asset_id = ?2",
                params![m.target_asset_id, m.derivative_asset_id],
            )?;

            // Fail Closed: abort the merge transaction if any active trashed record still points at the absorbed asset
            let remaining_trashed: i64 = tx.query_row(
                "SELECT COUNT(*) FROM trash_records WHERE asset_id = ?1 AND status = 'trashed'",
                params![m.derivative_asset_id],
                |r| r.get(0),
            )?;
            if remaining_trashed > 0 {
                return Err(DbError::InvalidInput(format!(
                    "cannot merge derivative asset #{}: {} active trash record(s) still reference it",
                    m.derivative_asset_id, remaining_trashed
                )));
            }

            // Clean up now-unreferenced absorbed asset row safely
            tx.execute(
                "DELETE FROM assets
                 WHERE id = ?1
                   AND NOT EXISTS (SELECT 1 FROM files WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM operation_journal WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM trash_records WHERE asset_id = ?1)",
                params![m.derivative_asset_id],
            )?;
        }
        if !report.matches.is_empty() {
            bump_catalog_generation_conn(&tx)?;
        }
        tx.commit()?;

        // Merging derivative assets can disambiguate previously-unlinked sidecars (`.thm`, `.xmp`)
        let mut sorted_storages: Vec<String> = affected_storages.into_iter().collect();
        sorted_storages.sort();
        for sid in sorted_storages {
            let _ = self.link_sidecar_files(&sid)?;
        }

        Ok(report)
    }

    // -------------------------------------------------------------------------
    // Phase 2: Operation Journal & Integrity Verification
    // -------------------------------------------------------------------------

}

#[cfg(any(test, feature = "legacy-benchmarks"))]
fn resolve_unlink_derivative_plan(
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
            "SELECT asset_id, content_id, storage_id, rel_path, role, presence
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
    let old_asset_id = old_asset_opt.ok_or_else(|| {
        DbError::InvalidInput(format!("file #{file_id} has no parent asset_id"))
    })?;

    let affected_files: Vec<UnlinkAffectedFile> = if let Some(cid) = content_id_opt {
        let mut stmt = conn.prepare(
            "SELECT id, storage_id, rel_path, role, presence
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


/// Check if a derivative JPEG stem matches or cleanly contains an original file stem
/// (e.g. `IMG_1364_1920x1200`, `_05A6547_1`, `1M5A1060-Edit`, `F-15_MG_8001`).
fn derivative_stem_matches(deriv_stem: &str, orig_stem: &str) -> bool {
    let ds = deriv_stem.trim().to_ascii_lowercase();
    let os = orig_stem.trim().to_ascii_lowercase();
    if ds.is_empty() || os.is_empty() {
        return false;
    }
    if ds == os {
        return true;
    }
    if os.len() < 4 {
        return false;
    }
    let Some(idx) = ds.find(&os) else {
        return false;
    };
    let os_bytes = os.as_bytes();
    let ds_bytes = ds.as_bytes();
    let before_ok = idx == 0
        || !ds_bytes[idx - 1].is_ascii_alphanumeric()
        || !os_bytes[0].is_ascii_alphanumeric();
    let after = idx + os.len();
    let after_ok = after == ds.len() || !ds_bytes[after].is_ascii_alphanumeric();
    before_ok && after_ok
}

/// Extract a DCF 8-character camera frame identifier `(series_key, frame_number)` from a stem
/// such as `1M5A6388`, `IMG_1234_edit`, `_MG_0010`, `CRW_6525`, `DSC01234`, or legacy Canon
/// `NNN_MMMM` (e.g. `146_4698`, `147_4703`).
fn extract_dcf_camera_frame(stem: &str) -> Option<(String, u32)> {
    let s = stem.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    if bytes.len() > 8 && bytes[8].is_ascii_alphanumeric() {
        return None;
    }
    let prefix = &bytes[..4];
    let digits = &bytes[4..8];
    if !digits.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }

    // Legacy Canon `NNN_MMMM` (3-digit folder number + '_' + 4-digit frame number, e.g. `146_4698`).
    // Normalize to a common series key `"#nnn_"` and encode `(folder * 10_000 + frame)` so
    // folder-rollover bursts (`146_4700` vs `147_4703`) are cleanly detected as distinct frames.
    if prefix[0].is_ascii_digit()
        && prefix[1].is_ascii_digit()
        && prefix[2].is_ascii_digit()
        && prefix[3] == b'_'
    {
        let folder = std::str::from_utf8(&prefix[..3]).ok()?.parse::<u32>().ok()?;
        let frame = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
        return Some(("#nnn_".to_string(), folder * 10_000 + frame));
    }

    if !prefix
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        || !prefix.iter().any(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    let prefix_str = std::str::from_utf8(prefix).ok()?.to_ascii_lowercase();
    let num = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
    Some((prefix_str, num))
}

fn dcf_prefixes_same_camera_series(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // Canon AdobeRGB replaces first char with '_' (e.g. `img_` <-> `_mg_`, `1m5a` <-> `_m5a`)
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    ab.len() == 4
        && bb.len() == 4
        && ab[1..] == bb[1..]
        && (ab[0] == b'_' || bb[0] == b'_')
}

/// Fail-Closed guard against high-speed burst false positives (e.g. 30fps `1M5A6388.JPG` vs
/// `1M5A6387.CR3` sharing the same 1/100s `timestamp+subsec`).
fn has_conflicting_camera_frame_stems<'a, I1, I2>(j_stems: I1, r_stems: I2) -> bool
where
    I1: IntoIterator<Item = &'a str>,
    I2: IntoIterator<Item = &'a str>,
{
    let j_frames: Vec<(String, u32)> = j_stems
        .into_iter()
        .filter_map(extract_dcf_camera_frame)
        .collect();
    let r_frames: Vec<(String, u32)> = r_stems
        .into_iter()
        .filter_map(extract_dcf_camera_frame)
        .collect();
    let mut found_match = false;
    let mut found_conflict = false;
    for (jp, jn) in &j_frames {
        for (rp, rn) in &r_frames {
            if dcf_prefixes_same_camera_series(jp, rp) {
                if jn == rn {
                    found_match = true;
                } else {
                    found_conflict = true;
                }
            }
        }
    }
    found_conflict && !found_match
}

fn is_enhanced_dng_stem(stem: &str) -> bool {
    let lower = stem.to_ascii_lowercase();
    const SUFFIXES: &[&str] = &[
        "-enhanced-nr",
        "_enhanced-nr",
        "_enhanced_nr",
        "-enhanced-sr",
        "_enhanced-sr",
        "_enhanced_sr",
        "-enhanced",
        "_enhanced",
        "-denoise",
        "_denoise",
        "-強化-nr",
        "_強化-nr",
        "_強化_nr",
        "-強化-sr",
        "_強化-sr",
        "_強化_sr",
        "-強化",
        "_強化",
    ];
    SUFFIXES.iter().any(|s| lower.ends_with(s) || lower.contains(s))
}

fn is_derivative_like_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "/retouch",
        "retouched/",
        "/edit/",
        "/edited/",
        "/export/",
        "/exported/",
        "/work/",
        "/small/",
        "/web/",
        "/sns/",
        "/wallpaper/",
        "/for_print/",
        "/photoshop/",
        "/lightroom/",
        "/resize",
    ];
    KEYWORDS.iter().any(|k| lower.contains(k))
}


const DERIVATIVE_FILES: &str = "SELECT f.id, f.asset_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.file_stem,
                        COALESCE(c.format, ''), COALESCE(c.media_kind, ''), f.byte_size
                 FROM files f
                 LEFT JOIN contents c ON c.id = f.content_id
                 WHERE f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role != 'sidecar'";

fn plan_derivatives(
    conn: &Connection,
    files_sql: &str,
    opts: &DerivativeLinkOptions,
) -> DbResult<DerivativeLinkReport> {
    #[derive(Debug, Clone)]
    struct FileBrief {
        file_id: i64,
        storage_id: String,
        rel_path: String,
        file_stem: String,
        format: String,
        media_kind: String,
        byte_size: i64,
    }

    #[derive(Debug, Clone)]
    struct AssetBrief {
        asset_id: i64,
        captured_at: String,
        captured_subsec: Option<String>,
        camera_model: Option<String>,
        camera_serial: Option<String>,
        focal_length_mm: Option<f64>,
        f_number: Option<f64>,
        shutter_speed_str: Option<String>,
        iso: Option<i64>,
        pixel_area: i64,
        duration_ms: Option<i64>,
        has_curation: bool,
        has_raw: bool,
        has_jpeg: bool,
        has_video: bool,
        files: Vec<FileBrief>,
    }

    let is_valid_captured_at =
        |ts: &str| -> bool { ts.len() >= 19 && &ts[..4] >= "1970" && &ts[..4] <= "2999" };

    let mut files_by_asset: HashMap<i64, Vec<FileBrief>> = HashMap::new();
    {
        let mut stmt = conn.prepare(files_sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(1)?,
                FileBrief {
                    file_id: r.get(0)?,
                    storage_id: r.get(2)?,
                    rel_path: r.get(3)?,
                    file_stem: r.get(4)?,
                    format: r.get(5)?,
                    media_kind: r.get(6)?,
                    byte_size: r.get(7)?,
                },
            ))
        })?;
        for row in rows {
            let (aid, fb) = row?;
            files_by_asset.entry(aid).or_default().push(fb);
        }
    }

    let mut raw_by_ts: HashMap<String, Vec<AssetBrief>> = HashMap::new();
    let mut dng_only: Vec<AssetBrief> = Vec::new();
    let mut jpg_only: Vec<AssetBrief> = Vec::new();
    let mut video_only: Vec<AssetBrief> = Vec::new();

    {
        let mut stmt = conn.prepare(
            "SELECT id, captured_at, captured_subsec, camera_model, camera_serial,
                    focal_length_mm, f_number, shutter_speed_str, iso, width, height,
                    duration_ms,
                    (CASE WHEN rating > 0 OR pick_status != 'unreviewed' OR is_favorite != 0 OR hot_pinned != 0 THEN 1 ELSE 0 END)
             FROM assets",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<f64>>(5)?,
                r.get::<_, Option<f64>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, i64>(12)? != 0,
            ))
        })?;
        for row in rows {
            let (
                asset_id,
                captured_at_opt,
                captured_subsec,
                camera_model,
                camera_serial,
                focal_length_mm,
                f_number,
                shutter_speed_str,
                iso,
                width,
                height,
                duration_ms,
                has_curation,
            ) = row?;
            let Some(mut files) = files_by_asset.remove(&asset_id) else {
                continue;
            };
            files.sort_by(|a, b| {
                a.rel_path
                    .cmp(&b.rel_path)
                    .then_with(|| a.file_id.cmp(&b.file_id))
            });
            let has_raw = files.iter().any(|f| f.media_kind == "raw");
            let has_non_dng_raw = files
                .iter()
                .any(|f| f.media_kind == "raw" && !f.format.eq_ignore_ascii_case("dng"));
            let has_dng = files.iter().any(|f| f.format.eq_ignore_ascii_case("dng"));
            let has_jpeg = files.iter().any(|f| f.format == "jpeg");
            let has_video = files.iter().any(|f| f.media_kind == "video");
            let captured_at = captured_at_opt.unwrap_or_default();
            let valid_ts = is_valid_captured_at(&captured_at);
            if !has_video && !valid_ts {
                continue;
            }
            let pixel_area = width.unwrap_or(0).saturating_mul(height.unwrap_or(0));
            let brief = AssetBrief {
                asset_id,
                captured_at: captured_at.clone(),
                captured_subsec,
                camera_model,
                camera_serial,
                focal_length_mm,
                f_number,
                shutter_speed_str,
                iso,
                pixel_area,
                duration_ms,
                has_curation,
                has_raw,
                has_jpeg,
                has_video,
                files,
            };
            if has_non_dng_raw && valid_ts {
                raw_by_ts.entry(captured_at).or_default().push(brief);
            } else if has_dng && !brief.has_video && valid_ts {
                dng_only.push(brief);
            } else if brief.has_jpeg && !brief.has_video && valid_ts {
                jpg_only.push(brief);
            } else if brief.has_video && !brief.has_raw && !brief.has_jpeg {
                video_only.push(brief);
            }
        }
    }

    // Classify DNG-only assets safely:
    // - If a non-DNG RAW original (CR3/CR2/NEF/ARW/etc.) exists at the same `captured_at`,
    //   OR the DNG stem carries a Lightroom/ACR Enhanced suffix (`-Enhanced-NR`, `-強化-NR`, etc.),
    //   treat it as a derivative candidate (Phase 1 RAW-anchored linking only).
    // - Otherwise keep it in `raw_by_ts` as a native camera DNG original (e.g. Leica / Ricoh / DJI).
    for dng in dng_only {
        let has_enhanced_suffix = dng.files.iter().any(|f| is_enhanced_dng_stem(&f.file_stem));
        if raw_by_ts.contains_key(&dng.captured_at) || has_enhanced_suffix {
            jpg_only.push(dng);
        } else {
            raw_by_ts
                .entry(dng.captured_at.clone())
                .or_default()
                .push(dng);
        }
    }

    // Sort deterministically by asset_id
    jpg_only.sort_by_key(|a| a.asset_id);
    for v in raw_by_ts.values_mut() {
        v.sort_by_key(|a| a.asset_id);
    }

    let is_compatible = |j: &AssetBrief, r: &AssetBrief| -> bool {
        opt_eq_ci_if_both(&j.camera_model, &r.camera_model)
            && opt_serial_eq_if_both(&j.camera_serial, &r.camera_serial)
            && opt_subsec_eq_if_both(&j.captured_subsec, &r.captured_subsec)
            && !has_conflicting_camera_frame_stems(
                j.files.iter().map(|f| f.file_stem.as_str()),
                r.files.iter().map(|f| f.file_stem.as_str()),
            )
    };

    let date_from = opts.captured_from.as_deref().map(|raw| {
        let s = raw.trim();
        match s.len() {
            4 => format!("{s}-01-01T00:00:00"),
            7 => format!("{s}-01T00:00:00"),
            10 => format!("{s}T00:00:00"),
            _ => s.to_string(),
        }
    });
    let date_to = opts.captured_to.as_deref().map(|raw| {
        let s = raw.trim();
        match s.len() {
            4 => format!("{s}-12-31T23:59:59"),
            7 => format!("{s}-31T23:59:59"),
            10 => format!("{s}T23:59:59"),
            _ => s.to_string(),
        }
    });
    let compiled_path_regex = opts
        .path_regex
        .as_deref()
        .map(compile_path_regex)
        .transpose()?;
    let in_storage_scope = |j: &AssetBrief| -> bool {
        if let Some(ref f) = date_from {
            if j.captured_at.as_str() < f.as_str() {
                return false;
            }
        }
        if let Some(ref t) = date_to {
            if j.captured_at.as_str() > t.as_str() {
                return false;
            }
        }
        j.files.iter().any(|f| {
            let storage_ok = match &opts.storage_id {
                Some(sid) => f.storage_id == *sid,
                None => true,
            };
            storage_ok
                && matches_rel_path_filter_with_regex(
                    &f.rel_path,
                    opts.path_prefix.as_deref(),
                    opts.path_contains.as_deref(),
                    compiled_path_regex.as_ref(),
                )
        })
    };

    let primary_path = |a: &AssetBrief| -> String {
        a.files
            .iter()
            .find(|f| f.media_kind == "raw")
            .or_else(|| a.files.first())
            .map(|f| f.rel_path.clone())
            .unwrap_or_default()
    };

    let evaluate_evidence = |cand: &AssetBrief,
                             target: &AssetBrief,
                             reason: &str|
     -> (DerivativeConfidence, String, Vec<String>, Vec<String>) {
        let is_j2j = reason.starts_with("jpeg_to_jpeg:");
        let is_wpv = reason == "wpv_asset_id";
        let is_unique = reason == "timestamp_unique";

        // `is_compatible` already guaranteed no conflicts whenever both sides are present.
        let serial_matched = cand.camera_serial.is_some() && target.camera_serial.is_some();
        let model_matched = cand.camera_model.is_some() && target.camera_model.is_some();
        let subsec_matched = normalize_subsec(cand.captured_subsec.as_deref()).is_some()
            && normalize_subsec(target.captured_subsec.as_deref()).is_some();
        let stem_matched = cand.files.iter().any(|cf| {
            target.files.iter().any(|tf| {
                derivative_stem_matches(&cf.file_stem, &tf.file_stem)
                    || (is_j2j && derivative_stem_matches(&tf.file_stem, &cf.file_stem))
            })
        });
        let exposure_matched = cand.focal_length_mm.is_some()
            && target.focal_length_mm == cand.focal_length_mm
            && cand.f_number.is_some()
            && target.f_number == cand.f_number
            && cand.shutter_speed_str.is_some()
            && target.shutter_speed_str == cand.shutter_speed_str
            && cand.iso.is_some()
            && target.iso == cand.iso;

        let mut matched = Vec::new();
        if is_wpv {
            matched.push("wpv_id".to_string());
        }
        matched.push("ts".to_string());
        if serial_matched {
            matched.push("serial".to_string());
        }
        if subsec_matched {
            matched.push("subsec".to_string());
        }
        if model_matched {
            matched.push("model".to_string());
        }
        if stem_matched {
            matched.push("stem".to_string());
        }
        if exposure_matched {
            matched.push("exposure".to_string());
        }
        if is_unique {
            matched.push("unique".to_string());
        }

        let mut missing = Vec::new();
        if !serial_matched {
            missing.push("no-serial".to_string());
        }
        if !model_matched {
            missing.push("no-model".to_string());
        }

        let confidence =
            if is_wpv || serial_matched || (subsec_matched && model_matched && stem_matched) {
                DerivativeConfidence::High
            } else if model_matched
                || (subsec_matched && stem_matched)
                || (exposure_matched && stem_matched)
            {
                DerivativeConfidence::Medium
            } else {
                DerivativeConfidence::Low
            };

        let prefix = if is_j2j { "j2j:" } else { "" };
        let evidence = if missing.is_empty() {
            format!("{prefix}{}", matched.join("+"))
        } else {
            format!("{prefix}{} ({})", matched.join("+"), missing.join(","))
        };
        (confidence, evidence, matched, missing)
    };

    let confidence_passes = |conf: DerivativeConfidence| -> bool {
        if conf < opts.min_confidence {
            return false;
        }
        if let Some(exact) = opts.exact_confidence {
            if conf != exact {
                return false;
            }
        }
        true
    };
    let evidence_needle = opts
        .evidence_contains
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let evidence_passes = |ev_key: &str| -> bool {
        match &evidence_needle {
            Some(sub) => ev_key.to_ascii_lowercase().contains(sub.as_str()),
            None => true,
        }
    };

    let mut report = DerivativeLinkReport {
        dry_run: opts.dry_run,
        scanned_jpeg_assets: jpg_only.iter().filter(|j| in_storage_scope(j)).count() as u64,
        scanned_video_assets: 0,
        ..Default::default()
    };
    let mut handled_ids: HashSet<i64> = HashSet::new();

    // Phase 1: JPEG-only -> RAW-backed Original Asset
    for j in &jpg_only {
        if !in_storage_scope(j) {
            continue;
        }
        let Some(raw_cands) = raw_by_ts.get(&j.captured_at) else {
            continue;
        };
        let compat: Vec<&AssetBrief> = raw_cands
            .iter()
            .filter(|r| r.asset_id != j.asset_id && is_compatible(j, r))
            .collect();
        if compat.is_empty() {
            continue;
        }

        let stem_hits: Vec<&AssetBrief> = compat
            .iter()
            .copied()
            .filter(|r| {
                j.files.iter().any(|jf| {
                    r.files
                        .iter()
                        .any(|rf| derivative_stem_matches(&jf.file_stem, &rf.file_stem))
                })
            })
            .collect();

        let j_sub_norm = normalize_subsec(j.captured_subsec.as_deref());
        let subsec_hits: Vec<&AssetBrief> = if let Some(js) = j_sub_norm.as_deref() {
            compat
                .iter()
                .copied()
                .filter(|r| normalize_subsec(r.captured_subsec.as_deref()).as_deref() == Some(js))
                .collect()
        } else {
            Vec::new()
        };

        // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
        let wpv_hit: Option<&AssetBrief> = j
            .files
            .iter()
            .find_map(|jf| wing_photovault_core::copy::parse_wpv_asset_id_from_name(&jf.file_stem))
            .and_then(|aid| {
                if aid == j.asset_id {
                    None
                } else {
                    compat.iter().copied().find(|r| r.asset_id == aid)
                }
            });

        let chosen: Option<(&AssetBrief, &'static str)> = if let Some(target) = wpv_hit {
            Some((target, "wpv_asset_id"))
        } else if stem_hits.len() == 1 {
            Some((stem_hits[0], "timestamp+stem"))
        } else if subsec_hits.len() == 1 {
            Some((subsec_hits[0], "timestamp+subsec"))
        } else if compat.len() == 1 {
            Some((compat[0], "timestamp_unique"))
        } else {
            let exp_hits: Vec<&AssetBrief> = compat
                .iter()
                .copied()
                .filter(|r| {
                    j.focal_length_mm.is_some()
                        && r.focal_length_mm == j.focal_length_mm
                        && j.f_number.is_some()
                        && r.f_number == j.f_number
                        && j.shutter_speed_str.is_some()
                        && r.shutter_speed_str == j.shutter_speed_str
                        && j.iso.is_some()
                        && r.iso == j.iso
                })
                .collect();
            if exp_hits.len() == 1 {
                Some((exp_hits[0], "timestamp+exposure"))
            } else {
                None
            }
        };

        match chosen {
            Some((target, reason)) => {
                handled_ids.insert(j.asset_id);
                let (confidence, evidence, matched_signals, missing_signals) =
                    evaluate_evidence(j, target, reason);
                if !confidence_passes(confidence) {
                    report.filtered_by_confidence += 1;
                    continue;
                }
                let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                if !evidence_passes(&ev_key) {
                    report.filtered_by_evidence += 1;
                    continue;
                }
                report.linked_assets += 1;
                report.linked_files += j.files.len() as u64;
                *report
                    .by_confidence
                    .entry(confidence.as_str().to_string())
                    .or_insert(0) += 1;
                *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                report.matches.push(DerivativeMatchRow {
                    derivative_asset_id: j.asset_id,
                    target_asset_id: target.asset_id,
                    derivative_file_ids: j.files.iter().map(|f| f.file_id).collect(),
                    derivative_path: primary_path(j),
                    target_path: primary_path(target),
                    captured_at: j.captured_at.clone(),
                    match_reason: reason.to_string(),
                    confidence,
                    evidence,
                    matched_signals,
                    missing_signals,
                });
            }
            None => {
                report.ambiguous_skipped += 1;
                if report.ambiguous_samples.len() < 20 {
                    report.ambiguous_samples.push(DerivativeAmbiguousRow {
                        derivative_asset_id: j.asset_id,
                        derivative_path: primary_path(j),
                        captured_at: j.captured_at.clone(),
                        candidate_paths: compat.iter().take(4).map(|c| primary_path(c)).collect(),
                    });
                }
            }
        }
    }

    // Phase 2: Remaining JPEG-only -> JPEG-only (same captured_at + compatible + stem-related)
    if opts.include_jpeg_to_jpeg {
        let mut rem_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
        for j in &jpg_only {
            if !handled_ids.contains(&j.asset_id) && !j.has_raw {
                rem_by_ts.entry(j.captured_at.clone()).or_default().push(j);
            }
        }
        let mut ts_keys: Vec<String> = rem_by_ts.keys().cloned().collect();
        ts_keys.sort();

        for ts in ts_keys {
            let grp = &rem_by_ts[&ts];
            if grp.len() < 2 {
                continue;
            }
            let mut ordered = grp.clone();
            ordered.sort_by(|a, b| {
                let a_deriv = is_derivative_like_path(&primary_path(a));
                let b_deriv = is_derivative_like_path(&primary_path(b));
                let a_max_sz = a.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
                let b_max_sz = b.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
                b.has_curation
                    .cmp(&a.has_curation)
                    .then_with(|| a_deriv.cmp(&b_deriv))
                    .then_with(|| b.pixel_area.cmp(&a.pixel_area))
                    .then_with(|| b_max_sz.cmp(&a_max_sz))
                    .then_with(|| a.asset_id.cmp(&b.asset_id))
            });

            // Each remaining asset looks for an unambiguous higher-ranked stem-related anchor
            let mut absorbed: HashSet<i64> = HashSet::new();
            for idx in 1..ordered.len() {
                let cand = ordered[idx];
                if !in_storage_scope(cand) {
                    continue;
                }
                let anchors: Vec<&AssetBrief> = ordered[..idx]
                    .iter()
                    .copied()
                    .filter(|anc| !absorbed.contains(&anc.asset_id))
                    .filter(|anc| is_compatible(cand, anc))
                    .filter(|anc| {
                        cand.files.iter().any(|cf| {
                            anc.files.iter().any(|af| {
                                derivative_stem_matches(&cf.file_stem, &af.file_stem)
                                    || derivative_stem_matches(&af.file_stem, &cf.file_stem)
                            })
                        })
                    })
                    .collect();
                if anchors.len() == 1 {
                    let target = anchors[0];
                    let reason = "jpeg_to_jpeg:timestamp+stem";
                    let (confidence, evidence, matched_signals, missing_signals) =
                        evaluate_evidence(cand, target, reason);
                    if !confidence_passes(confidence) {
                        report.filtered_by_confidence += 1;
                        continue;
                    }
                    let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                    if !evidence_passes(&ev_key) {
                        report.filtered_by_evidence += 1;
                        continue;
                    }
                    absorbed.insert(cand.asset_id);
                    report.linked_assets += 1;
                    report.linked_files += cand.files.len() as u64;
                    *report
                        .by_confidence
                        .entry(confidence.as_str().to_string())
                        .or_insert(0) += 1;
                    *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                    *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                    report.matches.push(DerivativeMatchRow {
                        derivative_asset_id: cand.asset_id,
                        target_asset_id: target.asset_id,
                        derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
                        derivative_path: primary_path(cand),
                        target_path: primary_path(target),
                        captured_at: cand.captured_at.clone(),
                        match_reason: reason.to_string(),
                        confidence,
                        evidence,
                        matched_signals,
                        missing_signals,
                    });
                }
            }
        }
    }

    // Phase 3: Video-only -> Video-only derivatives (e.g. transcoded `.mp4` -> original `.MOV`/`.AVI`)
    if opts.include_video_to_video && video_only.len() >= 2 {
        video_only.sort_by_key(|a| a.asset_id);

        let in_video_path_scope = |v: &AssetBrief| -> bool {
            v.files.iter().any(|f| {
                let storage_ok = match &opts.storage_id {
                    Some(sid) => f.storage_id == *sid,
                    None => true,
                };
                storage_ok
                    && matches_rel_path_filter_with_regex(
                        &f.rel_path,
                        opts.path_prefix.as_deref(),
                        opts.path_contains.as_deref(),
                        compiled_path_regex.as_ref(),
                    )
            })
        };

        let in_video_date_scope = |cand: &AssetBrief, target: Option<&AssetBrief>| -> bool {
            if date_from.is_none() && date_to.is_none() {
                return true;
            }
            let eff_ts = if is_valid_captured_at(&cand.captured_at) {
                Some(cand.captured_at.as_str())
            } else {
                target
                    .map(|t| t.captured_at.as_str())
                    .filter(|s| is_valid_captured_at(s))
            };
            let Some(ts) = eff_ts else {
                return false;
            };
            if let Some(ref f) = date_from {
                if ts < f.as_str() {
                    return false;
                }
            }
            if let Some(ref t) = date_to {
                if ts > t.as_str() {
                    return false;
                }
            }
            true
        };

        report.scanned_video_assets =
            video_only.iter().filter(|v| in_video_path_scope(v)).count() as u64;

        let video_container_rank = |a: &AssetBrief| -> u8 {
            if a.files
                .iter()
                .any(|f| matches!(f.format.as_str(), "mov" | "avi"))
            {
                0
            } else if a.files.iter().any(|f| f.format == "mp4") {
                1
            } else {
                2
            }
        };

        let video_anchor_cmp = |a: &AssetBrief, b: &AssetBrief| -> std::cmp::Ordering {
            let a_deriv = is_derivative_like_path(&primary_path(a));
            let b_deriv = is_derivative_like_path(&primary_path(b));
            let a_max_sz = a.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
            let b_max_sz = b.files.iter().map(|f| f.byte_size).max().unwrap_or(0);
            b.has_curation
                .cmp(&a.has_curation)
                .then_with(|| a_deriv.cmp(&b_deriv))
                .then_with(|| video_container_rank(a).cmp(&video_container_rank(b)))
                .then_with(|| b.pixel_area.cmp(&a.pixel_area))
                .then_with(|| b_max_sz.cmp(&a_max_sz))
                .then_with(|| a.asset_id.cmp(&b.asset_id))
        };

        let opt_duration_compatible_if_both = |a: Option<i64>, b: Option<i64>| -> bool {
            match (a, b) {
                (Some(da), Some(db)) if da > 0 && db > 0 => {
                    let tol = ((da.max(db) as u64) / 20).max(2_000);
                    da.abs_diff(db) <= tol
                }
                _ => true,
            }
        };

        let is_video_compatible = |cand: &AssetBrief, anc: &AssetBrief| -> bool {
            opt_eq_ci_if_both(&cand.camera_model, &anc.camera_model)
                && opt_serial_eq_if_both(&cand.camera_serial, &anc.camera_serial)
                && opt_duration_compatible_if_both(cand.duration_ms, anc.duration_ms)
                && !has_conflicting_camera_frame_stems(
                    cand.files.iter().map(|f| f.file_stem.as_str()),
                    anc.files.iter().map(|f| f.file_stem.as_str()),
                )
        };

        let shares_dir = |a: &AssetBrief, b: &AssetBrief| -> bool {
            a.files.iter().any(|af| {
                let ad = dir_key(&af.rel_path);
                b.files.iter().any(|bf| dir_key(&bf.rel_path) == ad)
            })
        };

        let video_stems_related = |cand: &AssetBrief, anc: &AssetBrief| -> bool {
            cand.files.iter().any(|cf| {
                anc.files.iter().any(|af| {
                    derivative_stem_matches(&cf.file_stem, &af.file_stem)
                        || derivative_stem_matches(&af.file_stem, &cf.file_stem)
                })
            })
        };

        let evaluate_video_evidence =
            |cand: &AssetBrief,
             target: &AssetBrief,
             reason: &str|
             -> (DerivativeConfidence, String, Vec<String>, Vec<String>) {
                let is_wpv = reason == "video_to_video:wpv_asset_id";
                let ts_matched = is_valid_captured_at(&cand.captured_at)
                    && is_valid_captured_at(&target.captured_at)
                    && cand.captured_at == target.captured_at;
                let same_dir = shares_dir(cand, target);
                let serial_matched = cand.camera_serial.is_some() && target.camera_serial.is_some();
                let model_matched = cand.camera_model.is_some() && target.camera_model.is_some();
                let duration_matched = matches!(
                    (cand.duration_ms, target.duration_ms),
                    (Some(a), Some(b)) if a > 0 && b > 0
                );
                let stem_matched = video_stems_related(cand, target);
                let fmt_upgrade = video_container_rank(target) < video_container_rank(cand);

                let mut matched = Vec::new();
                if is_wpv {
                    matched.push("wpv_id".to_string());
                }
                if ts_matched {
                    matched.push("ts".to_string());
                }
                if same_dir {
                    matched.push("same_dir".to_string());
                }
                if serial_matched {
                    matched.push("serial".to_string());
                }
                if model_matched {
                    matched.push("model".to_string());
                }
                if duration_matched {
                    matched.push("duration".to_string());
                }
                if stem_matched {
                    matched.push("stem".to_string());
                }
                if fmt_upgrade {
                    matched.push("fmt".to_string());
                }

                let mut missing = Vec::new();
                if !ts_matched {
                    missing.push("no-ts".to_string());
                }
                if !duration_matched {
                    missing.push("no-duration".to_string());
                }
                if !model_matched {
                    missing.push("no-model".to_string());
                }

                let confidence = if is_wpv
                    || serial_matched
                    || (ts_matched
                        && stem_matched
                        && (model_matched || duration_matched || same_dir))
                {
                    DerivativeConfidence::High
                } else if (same_dir
                    && stem_matched
                    && (duration_matched || model_matched || fmt_upgrade))
                    || (ts_matched && stem_matched)
                {
                    DerivativeConfidence::Medium
                } else {
                    DerivativeConfidence::Low
                };

                let evidence = if missing.is_empty() {
                    format!("v2v:{}", matched.join("+"))
                } else {
                    format!("v2v:{} ({})", matched.join("+"), missing.join(","))
                };
                (confidence, evidence, matched, missing)
            };

        let mut video_absorbed: HashSet<i64> = HashSet::new();
        let mut record_video_match =
            |cand: &AssetBrief,
             target: &AssetBrief,
             reason: &str,
             absorbed_set: &mut HashSet<i64>| {
                let (confidence, evidence, matched_signals, missing_signals) =
                    evaluate_video_evidence(cand, target, reason);
                if !confidence_passes(confidence) {
                    report.filtered_by_confidence += 1;
                    return;
                }
                let ev_key = format!("[{}] {}", confidence.short_label().trim(), evidence);
                if !evidence_passes(&ev_key) {
                    report.filtered_by_evidence += 1;
                    return;
                }
                absorbed_set.insert(cand.asset_id);
                report.linked_assets += 1;
                report.linked_files += cand.files.len() as u64;
                *report
                    .by_confidence
                    .entry(confidence.as_str().to_string())
                    .or_insert(0) += 1;
                *report.by_evidence.entry(ev_key).or_insert(0) += 1;
                *report.by_reason.entry(reason.to_string()).or_insert(0) += 1;
                let display_ts = if is_valid_captured_at(&cand.captured_at) {
                    cand.captured_at.clone()
                } else {
                    target.captured_at.clone()
                };
                report.matches.push(DerivativeMatchRow {
                    derivative_asset_id: cand.asset_id,
                    target_asset_id: target.asset_id,
                    derivative_file_ids: cand.files.iter().map(|f| f.file_id).collect(),
                    derivative_path: primary_path(cand),
                    target_path: primary_path(target),
                    captured_at: display_ts,
                    match_reason: reason.to_string(),
                    confidence,
                    evidence,
                    matched_signals,
                    missing_signals,
                });
            };

        // Priority 0: Exact WPV_<ASSETID> prefix embedded by `find --copy-to --unique-names`
        let video_by_id: HashMap<i64, &AssetBrief> =
            video_only.iter().map(|v| (v.asset_id, v)).collect();
        for cand in &video_only {
            if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                continue;
            }
            let wpv_target = cand
                .files
                .iter()
                .find_map(|vf| {
                    wing_photovault_core::copy::parse_wpv_asset_id_from_name(&vf.file_stem)
                })
                .and_then(|aid| {
                    if aid == cand.asset_id || video_absorbed.contains(&aid) {
                        None
                    } else {
                        video_by_id.get(&aid).copied()
                    }
                })
                .filter(|anc| is_video_compatible(cand, anc));
            if let Some(target) = wpv_target {
                if in_video_date_scope(cand, Some(target)) {
                    record_video_match(
                        cand,
                        target,
                        "video_to_video:wpv_asset_id",
                        &mut video_absorbed,
                    );
                }
            }
        }

        // Priority 1: Exact captured_at + stem match (cross-directory & cross-storage)
        let mut vid_by_ts: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
        for v in &video_only {
            if !video_absorbed.contains(&v.asset_id) && is_valid_captured_at(&v.captured_at) {
                vid_by_ts.entry(v.captured_at.clone()).or_default().push(v);
            }
        }
        let mut vid_ts_keys: Vec<String> = vid_by_ts.keys().cloned().collect();
        vid_ts_keys.sort();

        for ts in vid_ts_keys {
            let grp = &vid_by_ts[&ts];
            if grp.len() < 2 {
                continue;
            }
            let mut ordered = grp.clone();
            ordered.sort_by(|a, b| video_anchor_cmp(a, b));

            for idx in 1..ordered.len() {
                let cand = ordered[idx];
                if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                    continue;
                }
                let anchors: Vec<&AssetBrief> = ordered[..idx]
                    .iter()
                    .copied()
                    .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                    .filter(|anc| is_video_compatible(cand, anc))
                    .filter(|anc| video_stems_related(cand, anc))
                    .collect();
                if anchors.len() == 1 {
                    let target = anchors[0];
                    if in_video_date_scope(cand, Some(target)) {
                        record_video_match(
                            cand,
                            target,
                            "video_to_video:timestamp+stem",
                            &mut video_absorbed,
                        );
                    }
                } else if anchors.len() > 1 && in_video_date_scope(cand, None) {
                    report.ambiguous_skipped += 1;
                    if report.ambiguous_samples.len() < 20 {
                        report.ambiguous_samples.push(DerivativeAmbiguousRow {
                            derivative_asset_id: cand.asset_id,
                            derivative_path: primary_path(cand),
                            captured_at: cand.captured_at.clone(),
                            candidate_paths: anchors
                                .iter()
                                .take(4)
                                .map(|c| primary_path(c))
                                .collect(),
                        });
                    }
                }
            }
        }

        // Priority 2: Same directory + stem match (handles transcoded `.mp4` with stripped/shifted `captured_at`)
        let mut vid_by_dir: HashMap<String, Vec<&AssetBrief>> = HashMap::new();
        for v in &video_only {
            if video_absorbed.contains(&v.asset_id) {
                continue;
            }
            let mut seen_dirs: HashSet<String> = HashSet::new();
            for f in &v.files {
                let dk = dir_key(&f.rel_path);
                if seen_dirs.insert(dk.clone()) {
                    vid_by_dir.entry(dk).or_default().push(v);
                }
            }
        }
        let mut vid_dir_keys: Vec<String> = vid_by_dir.keys().cloned().collect();
        vid_dir_keys.sort();

        for dk in vid_dir_keys {
            let grp = &vid_by_dir[&dk];
            if grp.len() < 2 {
                continue;
            }
            let mut ordered = grp.clone();
            ordered.sort_by(|a, b| video_anchor_cmp(a, b));

            for idx in 1..ordered.len() {
                let cand = ordered[idx];
                if video_absorbed.contains(&cand.asset_id) || !in_video_path_scope(cand) {
                    continue;
                }
                let anchors: Vec<&AssetBrief> = ordered[..idx]
                    .iter()
                    .copied()
                    .filter(|anc| !video_absorbed.contains(&anc.asset_id))
                    .filter(|anc| is_video_compatible(cand, anc))
                    .filter(|anc| video_stems_related(cand, anc))
                    .filter(|anc| {
                        let fmt_upgrade = video_container_rank(anc) < video_container_rank(cand);
                        let deriv_path = is_derivative_like_path(&primary_path(cand));
                        let suffixed_stem = cand.files.iter().any(|cf| {
                            anc.files.iter().any(|af| {
                                !cf.file_stem.eq_ignore_ascii_case(&af.file_stem)
                                    && derivative_stem_matches(&cf.file_stem, &af.file_stem)
                            })
                        });
                        fmt_upgrade || deriv_path || suffixed_stem
                    })
                    .collect();
                if anchors.len() == 1 {
                    let target = anchors[0];
                    if in_video_date_scope(cand, Some(target)) {
                        record_video_match(
                            cand,
                            target,
                            "video_to_video:same_dir+stem",
                            &mut video_absorbed,
                        );
                    }
                } else if anchors.len() > 1 && in_video_date_scope(cand, anchors.first().copied()) {
                    report.ambiguous_skipped += 1;
                    if report.ambiguous_samples.len() < 20 {
                        report.ambiguous_samples.push(DerivativeAmbiguousRow {
                            derivative_asset_id: cand.asset_id,
                            derivative_path: primary_path(cand),
                            captured_at: if is_valid_captured_at(&cand.captured_at) {
                                cand.captured_at.clone()
                            } else {
                                anchors[0].captured_at.clone()
                            },
                            candidate_paths: anchors
                                .iter()
                                .take(4)
                                .map(|c| primary_path(c))
                                .collect(),
                        });
                    }
                }
            }
        }
    }

    Ok(report)
}

fn plan_unlink_v11(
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

impl Catalog {
    pub fn plan_derivative_jpegs(
        &self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        plan_derivatives(&self.inner.conn, DERIVATIVE_FILES, opts)
    }
    pub fn plan_unlink_derivative(&self, id: i64, all: bool) -> DbResult<UnlinkDerivativePlan> {
        plan_unlink_v11(&self.inner.conn, id, all)
    }
    pub fn unlink_derivative_file_with_scope(
        &mut self,
        id: i64,
        all: bool,
    ) -> DbResult<UnlinkDerivativeResult> {
        let tx = self
            .inner
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let plan = plan_unlink_v11(&tx, id, all)?;
        let cid = plan
            .content_id
            .ok_or_else(|| DbError::InvalidInput("missing derivative content".into()))?;
        tx.execute(
            "INSERT INTO assets(public_id,created_at,updated_at) VALUES(?1,?2,?2)",
            params![Uuid::now_v7().to_string(), crate::v11::now_utc_ns()?],
        )?;
        let new_asset_id = tx.last_insert_rowid();
        tx.execute(
            "DELETE FROM chosen WHERE asset_id=?1 AND content_id=?2",
            params![plan.old_asset_id, cid],
        )?;
        if tx.execute(
            "UPDATE asset_contents SET asset_id=?1 WHERE asset_id=?2 AND content_id=?3",
            params![new_asset_id, plan.old_asset_id, cid],
        )? != 1
        {
            return Err(DbError::InvalidInput("changed membership".into()));
        }
        for (table, role) in [("files", "role"), ("retained", "restore_role")] {
            tx.execute(&format!("UPDATE {table} SET {role}=CASE WHEN storage_key IN(SELECT storage_key FROM storage_config WHERE tier='backup') THEN 'backup' ELSE 'original' END WHERE {role}='exported' AND content_id=?1 AND asset_id=?2"),params![cid,new_asset_id])?;
        }
        for aid in [new_asset_id, plan.old_asset_id] {
            crate::v11::metadata::recompute_asset_metadata_in_tx(&tx, aid, true)?;
        }
        crate::v11::assets::bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(UnlinkDerivativeResult {
            file_id: id,
            storage_id: plan.storage_id,
            rel_path: plan.rel_path,
            old_asset_id: plan.old_asset_id,
            new_asset_id,
            affected_files: plan.affected_files,
        })
    }
    pub fn link_derivative_jpegs(
        &mut self,
        opts: &DerivativeLinkOptions,
    ) -> DbResult<DerivativeLinkReport> {
        if opts.dry_run {
            return self.plan_derivative_jpegs(opts);
        }
        let tx = self
            .inner
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let report = plan_derivatives(&tx, DERIVATIVE_FILES, opts)?;
        for m in &report.matches {
            tx.execute("UPDATE files SET role='exported' WHERE asset_id=?1 AND role NOT IN ('sidecar','deleted','trashed','quarantined')",[m.derivative_asset_id])?;
            tx.execute("UPDATE retained SET restore_role='exported' WHERE asset_id=?1 AND restore_role<>'sidecar'",[m.derivative_asset_id])?;
            crate::v11::V11Database::merge_in_tx(&tx, m.derivative_asset_id, m.target_asset_id)?;
        }
        tx.commit()?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    #[test]
    fn links_retouched_jpegs_safely_with_fail_closed_guards() {
        let mut db = Database::open_in_memory().unwrap();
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
        db.upsert_storage(&nas, "h1", StorageStatus::Offline).unwrap();
        let run_h = db.start_scan_run("ssd_hot", "full").unwrap();
        let run_n = db.start_scan_run("nas_bak", "full").unwrap();

        #[allow(clippy::too_many_arguments)]
        let mk = |sid: &str,
                  rel: &str,
                  ext: &str,
                  mk_kind: MediaKind,
                  fmt: &str,
                  role: FileRole,
                  hash: &str,
                  ts: &str,
                  subsec: Option<&str>,
                  cam: Option<&str>,
                  serial: Option<&str>,
                  w: Option<i64>,
                  h: Option<i64>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: rel.rsplit('/').next().unwrap().into(),
            file_stem: rel
                .rsplit('/')
                .next()
                .unwrap()
                .rsplit_once('.')
                .unwrap()
                .0
                .into(),
            ext: ext.into(),
            byte_size: 2000,
            mtime_ns: 1,
            ctime_ns: None,
            media_kind: mk_kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(ts.into()),
                captured_subsec: subsec.map(String::from),
                camera_model: cam.map(String::from),
                camera_serial: serial.map(String::from),
                width: w,
                height: h,
                ..Default::default()
            }),
        };

        // Originals on NAS (offline backup!)
        db.upsert_scanned_batch(
            &[
                // 1. Single RAW shot with leading-zero serial
                mk(
                    "nas_bak",
                    "2025/2025_11_03/1M5A1060.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Backup,
                    "h_raw1",
                    "2025-11-03T10:00:01",
                    Some("20"),
                    Some("Canon EOS R5m2"),
                    Some("0310112080"),
                    Some(8192),
                    Some(5464),
                ),
                // 2. Burst of 2 RAWs in the same second (different subsec)
                mk(
                    "nas_bak",
                    "2025/2025_11_03/1M5A1061.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Backup,
                    "h_raw2a",
                    "2025-11-03T10:00:05",
                    Some("10"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(8192),
                    Some(5464),
                ),
                mk(
                    "nas_bak",
                    "2025/2025_11_03/1M5A1062.CR3",
                    ".cr3",
                    MediaKind::Raw,
                    "cr3",
                    FileRole::Backup,
                    "h_raw2b",
                    "2025-11-03T10:00:05",
                    Some("45"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(8192),
                    Some(5464),
                ),
                // 3. Old 2003 burst of 2 RAWs without subsec
                mk(
                    "nas_bak",
                    "2003/CRW_6525.CRW",
                    ".crw",
                    MediaKind::Raw,
                    "crw",
                    FileRole::Backup,
                    "h_raw3a",
                    "2003-12-07T14:15:06",
                    None,
                    Some("Canon EOS 10D"),
                    None,
                    None,
                    None,
                ),
                mk(
                    "nas_bak",
                    "2003/CRW_6526.CRW",
                    ".crw",
                    MediaKind::Raw,
                    "crw",
                    FileRole::Backup,
                    "h_raw3b",
                    "2003-12-07T14:15:06",
                    None,
                    Some("Canon EOS 10D"),
                    None,
                    None,
                    None,
                ),
                // 4. JPEG-only original (no RAW)
                mk(
                    "nas_bak",
                    "2004/IMG_9011.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Backup,
                    "h_jpg_orig",
                    "2004-11-12T21:27:45",
                    None,
                    Some("Canon EOS 20D"),
                    None,
                    Some(3504),
                    Some(2336),
                ),
            ],
            run_n,
        )
        .unwrap();

        // Retouched JPEGs on Windows SSD Hot
        db.upsert_scanned_batch(
            &[
                // A. Lightroom export of 1M5A1060 with stripped leading zero in serial & suffix -Edit
                mk(
                    "ssd_hot",
                    "export/1M5A1060-Edit.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_exp1",
                    "2025-11-03T10:00:01",
                    Some("2"),
                    Some("Canon EOS R5m2"),
                    Some("310112080"),
                    Some(4096),
                    Some(2732),
                ),
                // B. EXIF-stripped (no camera/subsec) renamed wallpaper of 1M5A1060 -> timestamp_unique!
                mk(
                    "ssd_hot",
                    "wallpaper/blue_impulse_4k.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_exp1_wp",
                    "2025-11-03T10:00:01",
                    None,
                    None,
                    None,
                    Some(3840),
                    Some(2160),
                ),
                // C. Renamed burst export disambiguated by subsec='45' -> links to 1M5A1062!
                mk(
                    "ssd_hot",
                    "export/f15_afterburner.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_exp2b",
                    "2025-11-03T10:00:05",
                    Some("45"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(2048),
                    Some(1365),
                ),
                // D. Different camera at same second -> MUST NOT link!
                mk(
                    "ssd_hot",
                    "download/other_cam.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_other_cam",
                    "2025-11-03T10:00:01",
                    None,
                    Some("NIKON D3"),
                    None,
                    Some(2000),
                    Some(1333),
                ),
                // E. Different subsec at same second -> MUST NOT link!
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/1M5A1099.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_diff_sub",
                    "2025-11-03T10:00:01",
                    Some("88"),
                    Some("Canon EOS R5m2"),
                    None,
                    Some(8192),
                    Some(5464),
                ),
                // F. Genuinely ambiguous 2003 burst wallpaper (no subsec, renamed) -> ambiguous_skipped!
                mk(
                    "ssd_hot",
                    "wallpaper/BlueImpuls_5.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_ambig",
                    "2003-12-07T14:15:06",
                    None,
                    Some("Canon EOS 10D"),
                    None,
                    Some(1280),
                    Some(1024),
                ),
                // G. JPEG-only retouched small copy -> links to 2004/IMG_9011.JPG!
                mk(
                    "ssd_hot",
                    "2004/retouched/IMG_9011_web.jpg",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_j2j",
                    "2004-11-12T21:27:45",
                    None,
                    Some("Canon EOS 20D"),
                    None,
                    Some(1200),
                    Some(800),
                ),
                // H. High-speed burst neighbor with identical timestamp+subsec but different DCF frame number
                // (1M5A1063.JPG vs 1M5A1060.CR3) -> MUST NOT link!
                mk(
                    "ssd_hot",
                    "2025/2025_11_03/1M5A1063.JPG",
                    ".jpg",
                    MediaKind::Image,
                    "jpeg",
                    FileRole::Original,
                    "h_burst_neighbor",
                    "2025-11-03T10:00:01",
                    Some("20"),
                    Some("Canon EOS R5m2"),
                    Some("0310112080"),
                    Some(8192),
                    Some(5464),
                ),
            ],
            run_h,
        )
        .unwrap();

        let assets_before = db.status().unwrap().total_assets;

        // Dry-run must NOT mutate DB
        let dry = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(dry.linked_assets, 4); // A, B, C, G
        assert_eq!(dry.ambiguous_skipped, 1); // F
        assert_eq!(db.status().unwrap().total_assets, assets_before);

        // path_contains narrows candidate derivatives while still finding targets across all paths
        let first_path = dry.matches[0].derivative_path.clone();
        let filtered = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                path_contains: Some(first_path.to_ascii_uppercase()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered.linked_assets, 1);
        assert_eq!(filtered.matches[0].derivative_path, first_path);

        // Regression: an operation_journal entry referencing a derivative asset_id must be re-pointed
        // to target_asset_id instead of failing with SQLite FOREIGN KEY constraint error (787).
        let first_match = dry.matches[0].clone();
        let jid = db
            .insert_journal_entry(&JournalEntryInput {
                op_group_id: "g-deriv".into(),
                op_type: JournalOpType::Backup,
                state: JournalState::Committed,
                host_id: Some("h1".into()),
                asset_id: Some(first_match.derivative_asset_id),
                file_id: None,
                src_storage_id: Some("ssd_hot".into()),
                src_rel_path: Some(first_match.derivative_path.clone()),
                dst_storage_id: Some("nas_bak".into()),
                dst_rel_path: Some(first_match.derivative_path.clone()),
                expected_algo: None,
                expected_hash: None,
                actual_hash: None,
                byte_size: None,
                error_message: None,
            })
            .unwrap();

        // Apply
        let applied = db
            .link_derivative_jpegs(&DerivativeLinkOptions::default())
            .unwrap();
        assert_eq!(applied.linked_assets, 4);
        assert_eq!(applied.ambiguous_skipped, 1);
        assert_eq!(db.status().unwrap().total_assets, assets_before - 4);

        let jrow = db
            .list_journal_entries(&JournalFilter::default())
            .unwrap()
            .into_iter()
            .find(|r| r.id == jid)
            .unwrap();
        assert_eq!(jrow.asset_id, Some(first_match.target_asset_id));

        // Verify role='exported' query returns exactly the 4 linked derivatives
        let exported = db
            .find(&FindFilter {
                role: Some("exported".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(exported.len(), 4);

        // Verify 1M5A1060 Asset now holds CR3 + 1M5A1060-Edit.jpg + blue_impulse_4k.jpg
        let raw1 = db
            .find(&FindFilter {
                path_contains: Some("1M5A1060.CR3".into()),
                ..Default::default()
            })
            .unwrap();
        let raw1_aid = raw1[0].asset_id.unwrap();
        let asset_files = db
            .find(&FindFilter {
                asset_id: Some(raw1_aid),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(asset_files.len(), 3);
        assert!(asset_files.iter().any(|f| f.rel_path == "export/1M5A1060-Edit.jpg" && f.role == "exported"));
        assert!(asset_files.iter().any(|f| f.rel_path == "wallpaper/blue_impulse_4k.jpg" && f.role == "exported"));

        // Verify idempotency: running again links 0 new assets
        let second = db
            .link_derivative_jpegs(&DerivativeLinkOptions::default())
            .unwrap();
        assert_eq!(second.linked_assets, 0);
    }

    #[test]
    fn link_derivatives_confidence_tiers_and_filtering_work() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("local".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(10),
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
        let run = db.start_scan_run("ssd_hot", "full").unwrap();

        let mk_meta = |ts: &str, subsec: Option<&str>, model: Option<&str>, serial: Option<&str>| {
            Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: Some(ts.into()),
                captured_subsec: subsec.map(str::to_string),
                camera_make: Some("Canon".into()),
                camera_model: model.map(str::to_string),
                camera_serial: serial.map(str::to_string),
                ..Default::default()
            })
        };

        db.upsert_scanned_batch(
            &[
                // RAW 1: full EXIF (serial + subsec + model)
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0001.CR3".into(),
                    file_name: "IMG_0001.CR3".into(),
                    file_stem: "IMG_0001".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "r1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00", Some("12"), Some("EOS R5"), Some("0123456")),
                },
                // JPEG 1 (HIGH): serial + subsec + model + stem match
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "Export/IMG_0001_edit.jpg".into(),
                    file_name: "IMG_0001_edit.jpg".into(),
                    file_stem: "IMG_0001_edit".into(),
                    ext: "jpg".into(),
                    byte_size: 3_000_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "j1".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:00:00", Some("12"), Some("EOS R5"), Some("123456")),
                },
                // RAW 2: full EXIF
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0002.CR3".into(),
                    file_name: "IMG_0002.CR3".into(),
                    file_stem: "IMG_0002".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "r2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:01:00", Some("34"), Some("EOS R5"), Some("0123456")),
                },
                // JPEG 2 (MEDIUM): serial & subsec stripped, model + stem match
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "Export/IMG_0002_web.jpg".into(),
                    file_name: "IMG_0002_web.jpg".into(),
                    file_stem: "IMG_0002_web".into(),
                    ext: "jpg".into(),
                    byte_size: 1_500_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "j2".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:01:00", None, Some("EOS R5"), None),
                },
                // RAW 3: full EXIF
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "2026/IMG_0003.CR3".into(),
                    file_name: "IMG_0003.CR3".into(),
                    file_stem: "IMG_0003".into(),
                    ext: "cr3".into(),
                    byte_size: 40_000_000,
                    mtime_ns: 1,
                    ctime_ns: None,
                    media_kind: MediaKind::Raw,
                    format: "cr3".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "r3".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:02:00", Some("56"), Some("EOS R5"), Some("0123456")),
                },
                // JPEG 3 (LOW): serial, model, subsec all stripped; only timestamp + stem remain
                UpsertFileInput {
                    storage_id: "ssd_hot".into(),
                    rel_path: "Export/IMG_0003_sns.jpg".into(),
                    file_name: "IMG_0003_sns.jpg".into(),
                    file_stem: "IMG_0003_sns".into(),
                    ext: "jpg".into(),
                    byte_size: 800_000,
                    mtime_ns: 2,
                    ctime_ns: None,
                    media_kind: MediaKind::Image,
                    format: "jpeg".into(),
                    role: FileRole::Original,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "j3".into(),
                    partial_hash: None,
                    metadata: mk_meta("2026-10-01T10:02:00", None, None, None),
                },
            ],
            run,
        )
        .unwrap();

        // Dry-run all: should classify 1 high, 1 medium, 1 low
        let all = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.linked_assets, 3);
        assert_eq!(all.by_confidence.get("high"), Some(&1));
        assert_eq!(all.by_confidence.get("medium"), Some(&1));
        assert_eq!(all.by_confidence.get("low"), Some(&1));

        let m1 = all.matches.iter().find(|m| m.derivative_path.contains("IMG_0001")).unwrap();
        assert_eq!(m1.confidence, DerivativeConfidence::High);
        assert!(m1.matched_signals.contains(&"serial".to_string()));
        assert!(m1.missing_signals.is_empty());

        let m2 = all.matches.iter().find(|m| m.derivative_path.contains("IMG_0002")).unwrap();
        assert_eq!(m2.confidence, DerivativeConfidence::Medium);
        assert!(m2.matched_signals.contains(&"model".to_string()));
        assert!(m2.missing_signals.contains(&"no-serial".to_string()));

        let m3 = all.matches.iter().find(|m| m.derivative_path.contains("IMG_0003")).unwrap();
        assert_eq!(m3.confidence, DerivativeConfidence::Low);
        assert!(m3.missing_signals.contains(&"no-serial".to_string()));
        assert!(m3.missing_signals.contains(&"no-model".to_string()));

        // Apply only `--min-confidence high`: links ONLY IMG_0001, leaves 2 filtered out
        let high_only = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: false,
                min_confidence: DerivativeConfidence::High,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(high_only.linked_assets, 1);
        assert_eq!(high_only.filtered_by_confidence, 2);
        assert!(high_only.matches[0].derivative_path.contains("IMG_0001"));

        // Exact `--confidence low` preview shows ONLY IMG_0003 (IMG_0002 is filtered out)
        let low_only = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                exact_confidence: Some(DerivativeConfidence::Low),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(low_only.linked_assets, 1);
        assert_eq!(low_only.filtered_by_confidence, 1);
        assert!(low_only.matches[0].derivative_path.contains("IMG_0003"));

        // Evidence substring filter (e.g. "no-model" matches only IMG_0003; IMG_0002 is filtered_by_evidence)
        let ev_only = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                evidence_contains: Some("no-model".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ev_only.linked_assets, 1);
        assert_eq!(ev_only.filtered_by_evidence, 1);
        assert!(ev_only.matches[0].derivative_path.contains("IMG_0003"));

        // Date range filter (`captured_from` / `captured_to`) works on EXIF captured_at regardless of path
        let in_year = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                captured_from: Some("2026".into()),
                captured_to: Some("2026".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(in_year.linked_assets, 2);

        let other_year = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                captured_from: Some("2006".into()),
                captured_to: Some("2006".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(other_year.linked_assets, 0);
        assert_eq!(other_year.scanned_jpeg_assets, 0);

        // Legacy Canon NNN_MMMM (e.g. `147_4703` vs `146_4698`) must be detected as conflicting frames,
        // while same frame (`147_4703_edit` vs `147_4703`) matches cleanly and `YYYY_MMDD` is ignored.
        assert!(has_conflicting_camera_frame_stems(["147_4703"], ["146_4698"]));
        assert!(!has_conflicting_camera_frame_stems(["147_4703_edit"], ["147_4703"]));
        assert_eq!(extract_dcf_camera_frame("2024_0501"), None);

        // Regression: `has_present_content_hash_on_storage` must use covering index seeks on both
        // `contents` and `files` (never full-scanning `files` per journal entry).
        assert!(db.has_present_content_hash_on_storage("ssd_hot", "r1").unwrap());
        assert!(!db.has_present_content_hash_on_storage("ssd_hot", "nonexistent").unwrap());
        let mut plan_stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT 1
                 FROM contents c
                 CROSS JOIN files f
                 WHERE c.hash_algo IN ('blake3', 'sha256')
                   AND c.hash_hex = ?2
                   AND f.presence = 'present'
                   AND f.content_id = c.id
                   AND f.storage_id = ?1
                 LIMIT 1",
            )
            .unwrap();
        let plan_lines: Vec<String> = plan_stmt
            .query_map(params!["ssd_hot", "r1"], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan_joined = plan_lines.join(" | ");
        assert!(
            plan_joined.contains("sqlite_autoindex_contents_1")
                && plan_joined.contains("idx_files_presence_content_storage")
                && !plan_joined.contains("SCAN "),
            "unexpected query plan: {plan_joined}"
        );
    }

    #[test]
    fn links_lightroom_enhanced_dng_derivatives_and_preserves_native_dng() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("h1", "Host", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from("I:/Pictures"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            priority: Some(100),
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();

        let mk = |rel: &str, stem: &str, ext: &str, fmt: &str, hash: &str, cap: &str, sub: &str| {
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: rel.into(),
                file_name: format!("{stem}.{ext}"),
                file_stem: stem.into(),
                ext: ext.into(),
                byte_size: 40_000_000,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Raw,
                format: fmt.into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash.into(),
                partial_hash: None,
                metadata: Some(ExtractedMetadata {
                    captured_at: Some(cap.into()),
                    captured_subsec: Some(sub.into()),
                    camera_model: Some("Canon EOS R5".into()),
                    ..Default::default()
                }),
            }
        };

        let r = db.start_scan_run("ssd_hot", "full").unwrap();
        db.upsert_scanned_batch(
            &[
                // 1) Japanese Lightroom AI Denoise DNG (`-強化-NR`) alongside CR3 original
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9604.CR3",
                    "1M5A9604",
                    "cr3",
                    "cr3",
                    "h_cr3_9604",
                    "2024-12-08T10:11:12",
                    "42",
                ),
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9604-強化-NR.dng",
                    "1M5A9604-強化-NR",
                    "dng",
                    "dng",
                    "h_dng_9604_nr",
                    "2024-12-08T10:11:12",
                    "42",
                ),
                // 2) English Lightroom Super Resolution DNG (`-Enhanced-SR`) alongside CR3 original
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9605.CR3",
                    "1M5A9605",
                    "cr3",
                    "cr3",
                    "h_cr3_9605",
                    "2024-12-08T10:12:00",
                    "15",
                ),
                mk(
                    "2024/2024_12_08/100EOSR5/1M5A9605-Enhanced-SR.dng",
                    "1M5A9605-Enhanced-SR",
                    "dng",
                    "dng",
                    "h_dng_9605_sr",
                    "2024-12-08T10:12:00",
                    "15",
                ),
                // 3) Native camera DNG original + its Japanese Enhanced-NR DNG
                mk(
                    "2024/2024_12_08/Leica/L1000001.DNG",
                    "L1000001",
                    "dng",
                    "dng",
                    "h_leica_orig",
                    "2024-12-08T11:00:00",
                    "01",
                ),
                mk(
                    "2024/2024_12_08/Leica/L1000001-強化-NR.dng",
                    "L1000001-強化-NR",
                    "dng",
                    "dng",
                    "h_leica_nr",
                    "2024-12-08T11:00:00",
                    "01",
                ),
                // 4) Standalone native DNG with no other RAW -> must stay untouched original!
                mk(
                    "2024/2024_12_08/Leica/L1000002.DNG",
                    "L1000002",
                    "dng",
                    "dng",
                    "h_leica_solo",
                    "2024-12-08T11:05:00",
                    "02",
                ),
            ],
            r,
        )
        .unwrap();

        // Leading-slash `--path /2024/` works identically in `derivatives` and `duplicates`
        assert!(matches_rel_path_filter("2024/2024_12_08/a.dng", None, Some("/2024/")));
        assert!(!matches_rel_path_filter("old/2024/a.dng", None, Some("/2024/")));
        assert!(matches_rel_path_filter("old/2024/a.dng", None, Some("2024/")));

        let report = db
            .link_derivative_jpegs(&DerivativeLinkOptions {
                path_contains: Some("/2024/".into()),
                dry_run: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(report.linked_assets, 3);
        assert!(report
            .matches
            .iter()
            .all(|m| m.confidence == DerivativeConfidence::High));
        assert!(report
            .matches
            .iter()
            .any(|m| m.derivative_path.ends_with("1M5A9604-強化-NR.dng")
                && m.target_path.ends_with("1M5A9604.CR3")));
        assert!(report
            .matches
            .iter()
            .any(|m| m.derivative_path.ends_with("1M5A9605-Enhanced-SR.dng")
                && m.target_path.ends_with("1M5A9605.CR3")));
        assert!(report
            .matches
            .iter()
            .any(|m| m.derivative_path.ends_with("L1000001-強化-NR.dng")
                && m.target_path.ends_with("L1000001.DNG")));

        // Standalone native DNG remains an independent original!
        let solo = db
            .find(&FindFilter {
                path_contains: Some("L1000002".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(solo.len(), 1);
        assert_eq!(solo[0].role, "original");
    }

    #[test]
    fn video_derivatives_link_transcoded_mp4_to_original_mov_and_unlink_cleanly() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&archive.id, "full").unwrap();

        let mk_vid = |rel: &str,
                      name: &str,
                      stem: &str,
                      ext: &str,
                      fmt: &str,
                      size: u64,
                      hash: &str,
                      captured_at: Option<&str>,
                      duration_ms: Option<i64>,
                      fps: Option<f64>| UpsertFileInput {
            storage_id: archive.id.clone(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: size,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: captured_at.map(str::to_string),
                duration_ms,
                fps,
                ..Default::default()
            }),
        };

        let batch = vec![
            // Pair A: same dir, transcoded .mp4 lost captured_at (NULL) but has compatible duration_ms
            mk_vid("2012/2012_02_12/movie/MVI_4687.MOV", "MVI_4687.MOV", "MVI_4687", ".mov", "mov", 50_000_000, "h_mov_4687", Some("2012-02-12T14:30:00"), Some(15_200), Some(29.97)),
            mk_vid("2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", "MVI_4687", ".mp4", "mp4", 12_000_000, "h_mp4_4687", None, Some(15_400), Some(29.97)),
            UpsertFileInput {
                storage_id: archive.id.clone(),
                rel_path: "2012/2012_02_12/movie/MVI_4687.xmp".into(),
                file_name: "MVI_4687.xmp".into(),
                file_stem: "MVI_4687".into(),
                ext: ".xmp".into(),
                byte_size: 512,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                media_kind: MediaKind::Other,
                format: "xmp".into(),
                role: FileRole::Sidecar,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h_xmp_4687".into(),
                partial_hash: None,
                metadata: None,
            },

            // Pair B: cross-dir export with exact captured_at + duration -> High confidence
            mk_vid("2015/2015_08_01/MVI_1001.MOV", "MVI_1001.MOV", "MVI_1001", ".mov", "mov", 80_000_000, "h_mov_1001", Some("2015-08-01T11:00:00"), Some(30_000), Some(59.94)),
            mk_vid("Export/MVI_1001_web.mp4", "MVI_1001_web.mp4", "MVI_1001_web", ".mp4", "mp4", 10_000_000, "h_mp4_1001", Some("2015-08-01T11:00:00"), Some(30_100), Some(29.97)),

            // Non-match C: incompatible duration (60s vs 5s) must NOT link
            mk_vid("2012/2012_02_12/movie/MVI_9999.MOV", "MVI_9999.MOV", "MVI_9999", ".mov", "mov", 90_000_000, "h_mov_9999", Some("2012-02-12T15:00:00"), Some(60_000), Some(29.97)),
            mk_vid("2012/2012_02_12/movie/MVI_9999.mp4", "MVI_9999.mp4", "MVI_9999", ".mp4", "mp4", 3_000_000, "h_mp4_9999", None, Some(5_000), Some(29.97)),
        ];
        db.upsert_scanned_batch(&batch, run1).unwrap();

        let aid_of = |db: &Database, rel: &str| -> Option<i64> {
            db.conn
                .query_row("SELECT asset_id FROM files WHERE rel_path = ?1", params![rel], |r| r.get(0))
                .unwrap()
        };
        let mov_4687_aid = aid_of(&db, "2012/2012_02_12/movie/MVI_4687.MOV").unwrap();
        let mp4_4687_aid = aid_of(&db, "2012/2012_02_12/movie/MVI_4687.mp4").unwrap();
        assert_ne!(mov_4687_aid, mp4_4687_aid);
        // .xmp is initially NULL because MOV and mp4 have different asset_ids
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.xmp"), None);

        // --raw-only (include_video_to_video = false) must skip video derivatives
        let raw_only_plan = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                include_jpeg_to_jpeg: false,
                include_video_to_video: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(raw_only_plan.linked_assets, 0);

        // Date filter `--year 2012` should still match MVI_4687.mp4 via target's captured_at
        let year_2012_plan = db
            .plan_derivative_jpegs(&DerivativeLinkOptions {
                dry_run: true,
                captured_from: Some("2012".into()),
                captured_to: Some("2012".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(year_2012_plan.linked_assets, 1);
        assert_eq!(year_2012_plan.matches[0].target_asset_id, mov_4687_aid);
        assert_eq!(year_2012_plan.matches[0].derivative_asset_id, mp4_4687_aid);
        assert_eq!(year_2012_plan.matches[0].confidence, DerivativeConfidence::Medium);
        assert!(year_2012_plan.matches[0].evidence.starts_with("v2v:"));

        // Full link merges Pair A and Pair B, skips Non-match C, and auto-links MVI_4687.xmp!
        let link_rep = db
            .link_derivative_jpegs(&DerivativeLinkOptions::default())
            .unwrap();
        assert_eq!(link_rep.linked_assets, 2);
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.mp4"), Some(mov_4687_aid));
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.xmp"), Some(mov_4687_aid));
        assert_eq!(
            aid_of(&db, "Export/MVI_1001_web.mp4"),
            aid_of(&db, "2015/2015_08_01/MVI_1001.MOV")
        );
        assert_ne!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_9999.MOV"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_9999.mp4")
        );

        // Verify role = 'exported' on linked mp4 and unlink restores duration_ms / fps
        let (mp4_fid, mp4_role): (i64, String) = db
            .conn
            .query_row(
                "SELECT id, role FROM files WHERE rel_path = '2012/2012_02_12/movie/MVI_4687.mp4'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(mp4_role, "exported");

        let (old_aid, new_aid, _, _) = db.unlink_derivative_file(mp4_fid).unwrap();
        assert_eq!(old_aid, mov_4687_aid);
        assert_ne!(new_aid, mov_4687_aid);
        let (dur, fps): (Option<i64>, Option<f64>) = db
            .conn
            .query_row(
                "SELECT duration_ms, fps FROM assets WHERE id = ?1",
                params![new_aid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(dur, Some(15_400));
        assert!((fps.unwrap() - 29.97).abs() < 0.01);
    }

    #[test]
    fn codex_pr41_unlink_multi_copy_refuses_single_and_moves_content_atomically() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas = StorageConfig {
            id: "nas_backup".into(),
            root: PathBuf::from(r"\\nas\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas-1".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&archive.id, "full").unwrap();
        let run_n = db.start_scan_run(&nas.id, "full").unwrap();

        let mk_vid = |sid: &str, rel: &str, name: &str, ext: &str, fmt: &str, role: FileRole, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 10_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: ts.map(str::to_string),
                duration_ms: Some(15_000),
                fps: Some(29.97),
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                mk_vid("hdd_archive", "2012/2012_02_12/movie/MVI_4687.MOV", "MVI_4687.MOV", ".mov", "mov", FileRole::Original, "h_mov", Some("2012-02-12T18:44:34")),
                mk_vid("hdd_archive", "2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", ".mp4", "mp4", FileRole::Original, "h_mp4", None),
                UpsertFileInput {
                    storage_id: "hdd_archive".into(),
                    rel_path: "2012/2012_02_12/movie/MVI_4687.THM".into(),
                    file_name: "MVI_4687.THM".into(),
                    file_stem: "MVI_4687".into(),
                    ext: ".thm".into(),
                    byte_size: 4096,
                    mtime_ns: 1_700_000_000_000_000_000,
                    ctime_ns: None,
                    media_kind: MediaKind::Other,
                    format: "thm".into(),
                    role: FileRole::Sidecar,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: "h_thm".into(),
                    partial_hash: None,
                    metadata: None,
                },
            ],
            run_a,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_vid("nas_backup", "2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", ".mp4", "mp4", FileRole::Backup, "h_mp4", None)],
            run_n,
        )
        .unwrap();

        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);

        let (mov_aid, mp4_a_fid, mp4_n_fid, mp4_cid): (i64, i64, i64, i64) = {
            let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE rel_path LIKE '%MVI_4687.MOV'", [], |r| r.get(0)).unwrap();
            let (mp4_a_fid, mp4_cid): (i64, i64) = db.conn.query_row("SELECT id, content_id FROM files WHERE storage_id = 'hdd_archive' AND ext = '.mp4'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            let mp4_n_fid: i64 = db.conn.query_row("SELECT id FROM files WHERE storage_id = 'nas_backup' AND ext = '.mp4'", [], |r| r.get(0)).unwrap();
            (mov_aid, mp4_a_fid, mp4_n_fid, mp4_cid)
        };

        // Single-file unlink must fail closed and report both affected copies
        let err = db.unlink_derivative_file(mp4_a_fid).unwrap_err().to_string();
        assert!(err.contains("--all-copies"), "expected --all-copies hint, got: {err}");
        assert!(err.contains(&format!("#{mp4_a_fid}")));
        assert!(err.contains(&format!("#{mp4_n_fid}")));

        // Content-unit unlink (`all_copies = true`) moves both MP4 copies atomically and keeps MOV + THM on mov_aid
        let res = db.unlink_derivative_file_with_scope(mp4_a_fid, true).unwrap();
        assert_eq!(res.old_asset_id, mov_aid);
        assert_ne!(res.new_asset_id, mov_aid);
        assert_eq!(res.affected_files.len(), 2);

        let distinct_mp4_assets: i64 = db.conn.query_row(
            "SELECT COUNT(DISTINCT asset_id) FROM files WHERE content_id = ?1",
            params![mp4_cid],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(distinct_mp4_assets, 1);

        let (a_aid, a_role): (i64, String) = db.conn.query_row("SELECT asset_id, role FROM files WHERE id = ?1", params![mp4_a_fid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let (n_aid, n_role): (i64, String) = db.conn.query_row("SELECT asset_id, role FROM files WHERE id = ?1", params![mp4_n_fid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(a_aid, res.new_asset_id);
        assert_eq!(a_role, "original");
        assert_eq!(n_aid, res.new_asset_id);
        assert_eq!(n_role, "backup");

        // MOV and THM stay untouched on the original MOV asset
        let mov_after: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.mov'", [], |r| r.get(0)).unwrap();
        let thm_after: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.thm'", [], |r| r.get(0)).unwrap();
        assert_eq!(mov_after, mov_aid);
        assert_eq!(thm_after, mov_aid);
    }

    #[test]
    fn codex_pr41_derivative_merge_repoints_trash_records_and_rolls_back_on_failure() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let archive = StorageConfig {
            id: "hdd_archive".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-hdd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let hot = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-ssd".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&archive.id, "full").unwrap();
        let run_h = db.start_scan_run(&hot.id, "full").unwrap();

        let mk_vid = |sid: &str, name: &str, ext: &str, fmt: &str, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2012/2012_02_12/movie/{name}"),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 10_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: ts.map(str::to_string),
                duration_ms: Some(15_000),
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                mk_vid("hdd_archive", "MVI_4687.MOV", ".mov", "mov", "h_mov", Some("2012-02-12T18:44:34")),
                mk_vid("hdd_archive", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None),
            ],
            run_a,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_vid("ssd_hot", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None)],
            run_h,
        )
        .unwrap();

        let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.mov'", [], |r| r.get(0)).unwrap();
        let (hot_mp4_fid, mp4_aid, mp4_cid): (i64, i64, i64) = db.conn.query_row(
            "SELECT id, asset_id, content_id FROM files WHERE storage_id = 'ssd_hot' AND ext = '.mp4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();

        // Trash the ssd_hot copy while keeping hdd_archive copy present
        let trash_id = db
            .commit_trash_record(
                &TrashRecordInput {
                    file_id: hot_mp4_fid,
                    asset_id: Some(mp4_aid),
                    content_id: mp4_cid,
                    orig_storage_id: "ssd_hot".into(),
                    orig_rel_path: "2012/2012_02_12/movie/MVI_4687.mp4".into(),
                    orig_role: "original".into(),
                    trash_path: ".wing-photovault-trash/1_MVI_4687.mp4".into(),
                    hash_algo: "blake3".into(),
                    hash_hex: "h_mp4".into(),
                    byte_size: 10_000_000,
                    reason: "test".into(),
                    is_last_copy: false,
                    expires_at: None,
                },
                None,
            )
            .unwrap();

        // Part A: Failure while re-pointing trash_records must roll back the entire merge transaction
        db.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_trash_repoint
                 BEFORE UPDATE ON trash_records
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated trash repoint failure');
                 END;",
            )
            .unwrap();
        assert!(db.link_derivative_jpegs(&DerivativeLinkOptions::default()).is_err());
        let (arch_mp4_aid_after_fail, arch_mp4_role_after_fail): (i64, String) = db.conn.query_row(
            "SELECT asset_id, role FROM files WHERE storage_id = 'hdd_archive' AND ext = '.mp4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(arch_mp4_aid_after_fail, mp4_aid);
        assert_eq!(arch_mp4_role_after_fail, "original");
        let trash_aid_after_fail: Option<i64> = db.conn.query_row(
            "SELECT asset_id FROM trash_records WHERE id = ?1",
            params![trash_id],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(trash_aid_after_fail, Some(mp4_aid));

        // Part B: Drop trigger, merge succeeds, trash_records.asset_id is re-pointed to mov_aid (NOT NULL),
        // and restoring from trash attaches the restored file to mov_aid!
        db.conn.execute_batch("DROP TRIGGER temp.fail_trash_repoint;").unwrap();
        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);

        let (trash_aid_after_merge, trash_orig_role_after_merge): (Option<i64>, String) = db.conn.query_row(
            "SELECT asset_id, orig_role FROM trash_records WHERE id = ?1",
            params![trash_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(trash_aid_after_merge, Some(mov_aid));
        assert_eq!(trash_orig_role_after_merge, "exported");
        let (hot_role_while_trashed, hot_presence_while_trashed): (String, String) = db.conn.query_row(
            "SELECT role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(hot_role_while_trashed, "trashed");
        assert_eq!(hot_presence_while_trashed, "missing");

        db.commit_trash_restore(trash_id, None).unwrap();
        let (restored_aid, restored_presence, restored_role): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, presence, role FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(restored_aid, Some(mov_aid));
        assert_eq!(restored_presence, "present");
        assert_eq!(restored_role, "exported");
        let trash_status_after: String = db.conn.query_row(
            "SELECT status FROM trash_records WHERE id = ?1",
            params![trash_id],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(trash_status_after, "restored");
    }

    #[test]
    fn codex_pr41_derivative_merge_preserves_quarantine_and_unlink_restore_roles() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let make_st = |id: &str, tier: StorageTier| StorageConfig {
            id: id.into(),
            root: PathBuf::from(format!(r"F:\{id}")),
            media: MediaType::Hdd,
            tier,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some(id.into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let archive = make_st("hdd_archive", StorageTier::Archive);
        let hot = make_st("ssd_hot", StorageTier::Hot);
        db.upsert_storage(&archive, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&hot, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&archive.id, "full").unwrap();
        let run_h = db.start_scan_run(&hot.id, "full").unwrap();

        let mk_vid = |sid: &str, name: &str, ext: &str, fmt: &str, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2012/2012_02_12/movie/{name}"),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 10_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Video,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: ts.map(str::to_string),
                duration_ms: Some(15_000),
                ..Default::default()
            }),
        };

        db.upsert_scanned_batch(
            &[
                mk_vid("hdd_archive", "MVI_4687.MOV", ".mov", "mov", "h_mov", Some("2012-02-12T18:44:34")),
                mk_vid("hdd_archive", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None),
            ],
            run_a,
        )
        .unwrap();
        db.upsert_scanned_batch(
            &[mk_vid("ssd_hot", "MVI_4687.mp4", ".mp4", "mp4", "h_mp4", None)],
            run_h,
        )
        .unwrap();

        let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE ext = '.mov'", [], |r| r.get(0)).unwrap();
        let arch_mp4_fid: i64 = db.conn.query_row("SELECT id FROM files WHERE storage_id = 'hdd_archive' AND ext = '.mp4'", [], |r| r.get(0)).unwrap();
        let (hot_mp4_fid, mp4_aid, mp4_cid): (i64, i64, i64) = db.conn.query_row(
            "SELECT id, asset_id, content_id FROM files WHERE storage_id = 'ssd_hot' AND ext = '.mp4'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();

        // Quarantine the ssd_hot copy before linking
        let qid = db
            .commit_quarantine_record(&QuarantineRecordInput {
                file_id: hot_mp4_fid,
                asset_id: Some(mp4_aid),
                content_id: mp4_cid,
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: "2012/2012_02_12/movie/MVI_4687.mp4".into(),
                orig_role: "original".into(),
                quarantine_path: ".wing-photovault-quarantine/1_MVI_4687.mp4".into(),
                hash_algo: "blake3".into(),
                hash_hex: "h_mp4".into(),
                byte_size: 10_000_000,
                reason: "duplicate".into(),
            })
            .unwrap();

        // Link hdd_archive MP4 -> MOV: quarantined copy keeps role='quarantined', gets asset_id=mov_aid, orig_role='exported'
        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);

        let (q_aid, q_orig_role): (Option<i64>, String) = db.conn.query_row(
            "SELECT asset_id, orig_role FROM quarantine_records WHERE id = ?1",
            params![qid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(q_aid, Some(mov_aid));
        assert_eq!(q_orig_role, "exported");
        let (f_aid, f_role, f_pres): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(f_aid, Some(mov_aid));
        assert_eq!(f_role, "quarantined");
        assert_eq!(f_pres, "missing");

        // Restore from quarantine -> becomes present + exported on mov_aid
        db.commit_quarantine_restore(qid).unwrap();
        let (f_aid, f_role, f_pres): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        let q_status: String = db.conn.query_row("SELECT status FROM quarantine_records WHERE id = ?1", params![qid], |r| r.get(0)).unwrap();
        assert_eq!(f_aid, Some(mov_aid));
        assert_eq!(f_role, "exported");
        assert_eq!(f_pres, "present");
        assert_eq!(q_status, "restored");

        // Now quarantine ssd_hot copy again and unlink the content with `--all-copies`:
        // active quarantine record must re-point to new_asset_id AND restore orig_role back to 'original'
        let qid2 = db
            .commit_quarantine_record(&QuarantineRecordInput {
                file_id: hot_mp4_fid,
                asset_id: Some(mov_aid),
                content_id: mp4_cid,
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: "2012/2012_02_12/movie/MVI_4687.mp4".into(),
                orig_role: "exported".into(),
                quarantine_path: ".wing-photovault-quarantine/2_MVI_4687.mp4".into(),
                hash_algo: "blake3".into(),
                hash_hex: "h_mp4".into(),
                byte_size: 10_000_000,
                reason: "duplicate".into(),
            })
            .unwrap();

        let unlink_res = db.unlink_derivative_file_with_scope(arch_mp4_fid, true).unwrap();
        assert_ne!(unlink_res.new_asset_id, mov_aid);
        let (q2_aid, q2_orig_role): (Option<i64>, String) = db.conn.query_row(
            "SELECT asset_id, orig_role FROM quarantine_records WHERE id = ?1",
            params![qid2],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(q2_aid, Some(unlink_res.new_asset_id));
        assert_eq!(q2_orig_role, "original");

        db.commit_quarantine_restore(qid2).unwrap();
        let (f2_aid, f2_role, f2_pres): (Option<i64>, String, String) = db.conn.query_row(
            "SELECT asset_id, role, presence FROM files WHERE id = ?1",
            params![hot_mp4_fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(f2_aid, Some(unlink_res.new_asset_id));
        assert_eq!(f2_role, "original");
        assert_eq!(f2_pres, "present");
    }
}
