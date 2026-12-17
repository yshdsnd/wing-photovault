use super::*;

#[derive(Debug, Clone)]
pub struct ExistingFileSig {
    pub file_id: i64,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub content_id: Option<i64>,
    pub asset_id: Option<i64>,
}

/// Compact, immutable snapshot for the incremental scan walker. Keep paths
/// together and compare the full UTF-8 bytes, not just a path hash.
#[derive(Default)]
pub struct ScanIndex {
    paths: String,
    entries: Vec<ScanEntry>,
    registered: usize,
}

struct ScanEntry {
    path: std::ops::Range<usize>,
    file_id: i64,
    byte_size: u64,
    mtime_ns: i64,
}

impl ScanIndex {
    pub fn registered_count(&self) -> usize {
        self.registered
    }

    pub fn unchanged_id(&self, path: &str, byte_size: u64, mtime_ns: i64) -> Option<i64> {
        let i = self.entries.binary_search_by(|entry| {
            self.paths[entry.path.clone()].cmp(path)
        }).ok()?;
        let entry = &self.entries[i];
        (entry.byte_size == byte_size && entry.mtime_ns == mtime_ns).then_some(entry.file_id)
    }
}

#[derive(Debug, Clone)]
pub struct UpsertFileInput {
    pub storage_id: String,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: Option<i64>,
    pub media_kind: MediaKind,
    pub format: String,
    pub role: FileRole,
    pub hash_algo: HashAlgorithm,
    pub hash_hex: String,
    pub partial_hash: Option<String>,
    pub metadata: Option<ExtractedMetadata>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PairReport {
    pub pairs_merged: u64,
    pub ambiguous_skipped: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SidecarConflict {
    pub file_id: i64,
    pub storage_id: String,
    pub rel_path: String,
    pub candidate_asset_id: i64,
    pub existing_asset_ids: Vec<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SidecarLinkReport {
    pub linked: u64,
    pub unmatched_or_ambiguous: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<SidecarConflict>,
}


#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanRunSummary {
    pub scan_run_id: i64,
    pub storage_id: String,
    pub mode: String,
    pub status: String,
    pub files_scanned: u64,
    pub files_added: u64,
    pub files_updated: u64,
    pub files_skipped: u64,
    pub files_missing: u64,
    pub bytes_hashed: u64,
    pub error_count: u64,
    pub raw_jpeg_merged: u64,
}


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
    /// Check whether a content hash already exists in the catalog with at least one present file
    /// (O(log N) lookup via `UNIQUE(hash_algo, hash_hex)`), used by `wingpv ingest` to skip
    /// already-imported files from reused SD/CFexpress cards without creating duplicates.
    /// Load all distinct `byte_size` values currently present in the catalog for fast in-memory
    /// pre-filtering during parallel `ingest`.
    pub fn load_present_content_sizes(&self) -> DbResult<std::collections::HashSet<u64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT c.byte_size
             FROM contents c
             JOIN files f ON f.content_id = c.id
             WHERE f.presence = 'present'",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut set = std::collections::HashSet::new();
        for r in rows {
            let sz = r?;
            if sz >= 0 {
                set.insert(sz as u64);
            }
        }
        Ok(set)
    }

    /// Pre-filter via `idx_contents_size`: returns true if any present file
    /// in the catalog has the exact same `byte_size`. If false, a content-hash match is impossible.
    pub fn has_present_content_size(&self, byte_size: u64) -> DbResult<bool> {
        // Keep contents first in both probes. Without ANALYZE, SQLite can otherwise
        // walk every present file before ruling out a single size or partial hash.
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row([byte_size as i64], |r| r.get(0))?)
    }

    /// Check same-size candidates via `idx_contents_size`:
    /// returns true if any present catalog entry with `byte_size` either matches `partial_hash`
    /// or has `partial_hash IS NULL` (Fail Closed fallback to full hash).
    pub fn has_present_content_size_and_partial(
        &self,
        byte_size: u64,
        partial_hash: &str,
    ) -> DbResult<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND (c.partial_hash = ?2 OR c.partial_hash IS NULL)
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row(params![byte_size as i64, partial_hash], |r| r.get(0))?)
    }

    pub fn has_present_content_hash(
        &self,
        algo: HashAlgorithm,
        hash_hex: &str,
    ) -> DbResult<bool> {
        let exists: i64 = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                JOIN files f ON f.content_id = c.id
                WHERE c.hash_algo = ?1
                  AND c.hash_hex = ?2
                  AND f.presence = 'present'
            )",
            params![algo.as_str(), hash_hex],
            |r| r.get(0),
        )?;
        Ok(exists != 0)
    }

    pub fn start_scan_run(&self, storage_id: &str, mode: &str) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO scan_runs (storage_id, started_at, mode, status) VALUES (?1, ?2, ?3, 'running')",
            params![storage_id, now, mode],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_scan_run(&self, summary: &ScanRunSummary, message: Option<&str>) -> DbResult<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE scan_runs SET
                finished_at = ?1,
                status = ?2,
                files_scanned = ?3,
                files_added = ?4,
                files_updated = ?5,
                files_skipped = ?6,
                files_missing = ?7,
                bytes_hashed = ?8,
                error_count = ?9,
                message = ?10
             WHERE id = ?11",
            params![
                now,
                summary.status,
                summary.files_scanned as i64,
                summary.files_added as i64,
                summary.files_updated as i64,
                summary.files_skipped as i64,
                summary.files_missing as i64,
                summary.bytes_hashed as i64,
                summary.error_count as i64,
                message,
                summary.scan_run_id,
            ],
        )?;
        Ok(())
    }

    pub fn scan_file_count(&self, storage_id: &str) -> DbResult<usize> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM files INDEXED BY idx_files_storage_presence
             WHERE storage_id = ?1 AND presence = 'present'
             AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            [storage_id],
            |row| row.get(0),
        )?)
    }

    pub fn load_scan_index(&self, storage_id: &str) -> DbResult<ScanIndex> {
        // Read in rowid order within this storage, then sort the offsets
        // in place. Ordering by path in SQLite can cause random table reads.
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id IS NOT NULL
             FROM files INDEXED BY idx_files_storage_presence
             WHERE storage_id = ?1 AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let mut rows = stmt.query([storage_id])?;
        let mut index = ScanIndex::default();
        while let Some(row) = rows.next()? {
            index.registered += 1;
            if !row.get::<_, bool>(4)? {
                continue; // A file without a Content must be processed again.
            }
            let start = index.paths.len();
            index.paths.push_str(&row.get::<_, String>(1)?);
            index.entries.push(ScanEntry {
                path: start..index.paths.len(),
                file_id: row.get(0)?,
                byte_size: row.get::<_, i64>(2)? as u64,
                mtime_ns: row.get(3)?,
            });
        }
        let paths = &index.paths;
        index.entries.sort_unstable_by(|a, b| paths[a.path.clone()].cmp(&paths[b.path.clone()]));
        Ok(index)
    }

    pub fn load_storage_file_index(
        &self,
        storage_id: &str,
    ) -> DbResult<HashMap<String, ExistingFileSig>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id, asset_id
             FROM files
             WHERE storage_id = ?1
               AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let rows = stmt.query_map(params![storage_id], |r| {
            let rel_path: String = r.get(1)?;
            let sig = ExistingFileSig {
                file_id: r.get(0)?,
                byte_size: r.get::<_, i64>(2)? as u64,
                mtime_ns: r.get(3)?,
                content_id: r.get(4)?,
                asset_id: r.get(5)?,
            };
            Ok((rel_path, sig))
        })?;

        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// Updates existence check timestamp (`last_seen_at`) WITHOUT overwriting `last_verified_at`.
    pub fn touch_unchanged_files(&mut self, file_ids: &[i64], scan_run_id: i64) -> DbResult<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut restored = false;
        {
            // Including presence in SET rewrites every index containing it,
            // even for the common case of an already-present file.
            let mut stmt = tx.prepare_cached(
                "UPDATE files SET last_seen_scan_id = ?1, last_seen_at = ?2, updated_at = ?2
                 WHERE id = ?3 AND presence = 'present'",
            )?;
            let mut restore = tx.prepare_cached(
                "UPDATE files SET presence = 'present', last_seen_scan_id = ?1,
                    last_seen_at = ?2, updated_at = ?2 WHERE id = ?3",
            )?;
            for &fid in file_ids {
                if stmt.execute(params![scan_run_id, now, fid])? == 0 {
                    restored |= restore.execute(params![scan_run_id, now, fid])? > 0;
                }
            }
        }
        if restored {
            advance_summaries(&tx, SummaryChange::Placement)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_scanned_batch(
        &mut self,
        items: &[UpsertFileInput],
        scan_run_id: i64,
    ) -> DbResult<(u64, u64)> {
        if items.is_empty() {
            return Ok((0, 0));
        }

        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut added = 0u64;
        let mut updated = 0u64;
        let mut placement_changed = false;
        let mut metadata_changed = false;
        let mut asset_created = false;

        for item in items {
            // 1. Upsert content by (hash_algo, hash_hex)
            tx.prepare_cached(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, partial_hash, media_kind, format, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(hash_algo, hash_hex) DO NOTHING",
            )?.execute(
                params![
                    item.hash_algo.as_str(),
                    item.hash_hex,
                    item.byte_size as i64,
                    item.partial_hash,
                    item.media_kind.as_str(),
                    item.format,
                    now,
                ],
            )?;

            let content_id: i64 = tx.prepare_cached(
                "SELECT id FROM contents WHERE hash_algo = ?1 AND hash_hex = ?2",
            )?.query_row(
                params![item.hash_algo.as_str(), item.hash_hex],
                |r| r.get(0),
            )?;

            // 2. Upsert content_metadata if available
            if let Some(meta) = item.metadata.as_ref() {
                tx.prepare_cached(
                    "INSERT INTO content_metadata (
                        content_id, extractor, captured_at, captured_subsec,
                        camera_make, camera_model, camera_serial,
                        lens_model_raw, lens_model,
                        focal_length_mm, focal_length_35mm, f_number,
                        shutter_speed_s, shutter_speed_str, iso, exposure_bias,
                        width, height, orientation, gps_lat, gps_lon,
                        duration_ms, fps, raw_json, extracted_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                        ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25
                     )
                     ON CONFLICT(content_id) DO UPDATE SET
                        extractor = excluded.extractor,
                        captured_at = COALESCE(excluded.captured_at, content_metadata.captured_at),
                        captured_subsec = COALESCE(excluded.captured_subsec, content_metadata.captured_subsec),
                        camera_make = COALESCE(excluded.camera_make, content_metadata.camera_make),
                        camera_model = COALESCE(excluded.camera_model, content_metadata.camera_model),
                        camera_serial = COALESCE(excluded.camera_serial, content_metadata.camera_serial),
                        lens_model_raw = COALESCE(excluded.lens_model_raw, content_metadata.lens_model_raw),
                        lens_model = COALESCE(excluded.lens_model, content_metadata.lens_model),
                        focal_length_mm = COALESCE(excluded.focal_length_mm, content_metadata.focal_length_mm),
                        focal_length_35mm = COALESCE(excluded.focal_length_35mm, content_metadata.focal_length_35mm),
                        f_number = COALESCE(excluded.f_number, content_metadata.f_number),
                        shutter_speed_s = COALESCE(excluded.shutter_speed_s, content_metadata.shutter_speed_s),
                        shutter_speed_str = COALESCE(excluded.shutter_speed_str, content_metadata.shutter_speed_str),
                        iso = COALESCE(excluded.iso, content_metadata.iso),
                        exposure_bias = COALESCE(excluded.exposure_bias, content_metadata.exposure_bias),
                        width = COALESCE(excluded.width, content_metadata.width),
                        height = COALESCE(excluded.height, content_metadata.height),
                        orientation = COALESCE(excluded.orientation, content_metadata.orientation),
                        gps_lat = COALESCE(excluded.gps_lat, content_metadata.gps_lat),
                        gps_lon = COALESCE(excluded.gps_lon, content_metadata.gps_lon),
                        duration_ms = COALESCE(excluded.duration_ms, content_metadata.duration_ms),
                        fps = COALESCE(excluded.fps, content_metadata.fps),
                        raw_json = COALESCE(excluded.raw_json, content_metadata.raw_json),
                        extracted_at = excluded.extracted_at",
                )?.execute(
                    params![
                        content_id,
                        meta.extractor,
                        meta.captured_at,
                        meta.captured_subsec,
                        meta.camera_make,
                        meta.camera_model,
                        meta.camera_serial,
                        meta.lens_model_raw,
                        meta.lens_model,
                        meta.focal_length_mm,
                        meta.focal_length_35mm,
                        meta.f_number,
                        meta.shutter_speed_s,
                        meta.shutter_speed_str,
                        meta.iso,
                        meta.exposure_bias,
                        meta.width,
                        meta.height,
                        meta.orientation,
                        meta.gps_lat,
                        meta.gps_lon,
                        meta.duration_ms,
                        meta.fps,
                        meta.raw_json,
                        now,
                    ],
                )?;
            }

            // 3. Resolve asset_id:
            //    - Sidecars (`.xmp`, `.thm`) NEVER create standalone logical assets; they link
            //      to an unambiguous parent asset in the same directory if already present (or stay
            //      NULL until `link_sidecar_files` runs at the end of the scan).
            //    - Media files reuse an existing asset for the same content (e.g. NAS backup) or
            //      perform O(1) indexed in-batch RAW+JPEG pairing.
            let asset_id: Option<i64> = if item.role == FileRole::Sidecar {
                find_in_batch_sidecar_parent_asset(&tx, item, content_id)?
            } else {
                let mut existing_asset_id: Option<i64> = tx.prepare_cached(
                    "SELECT asset_id FROM files WHERE content_id = ?1 AND asset_id IS NOT NULL LIMIT 1",
                )?.query_row(params![content_id], |r| r.get(0)).optional()?;

                if existing_asset_id.is_none() {
                    existing_asset_id = find_in_batch_raw_jpeg_asset(&tx, item)?;
                }

                let resolved = if let Some(aid) = existing_asset_id {
                    if let Some(meta) = item.metadata.as_ref() {
                        // Missing values retain the stored metadata. Only advance
                        // the asset timestamp when at least one value changes.
                        metadata_changed |= tx.prepare_cached(
                            "UPDATE assets SET
                                captured_at = COALESCE(?1, captured_at),
                                captured_subsec = COALESCE(?2, captured_subsec),
                                camera_make = COALESCE(?3, camera_make),
                                camera_model = COALESCE(?4, camera_model),
                                camera_serial = COALESCE(?5, camera_serial),
                                lens_model_raw = COALESCE(?6, lens_model_raw),
                                lens_model = COALESCE(?7, lens_model),
                                focal_length_mm = COALESCE(?8, focal_length_mm),
                                focal_length_35mm = COALESCE(?9, focal_length_35mm),
                                f_number = COALESCE(?10, f_number),
                                shutter_speed_s = COALESCE(?11, shutter_speed_s),
                                shutter_speed_str = COALESCE(?12, shutter_speed_str),
                                iso = COALESCE(?13, iso),
                                exposure_bias = COALESCE(?14, exposure_bias),
                                width = COALESCE(?15, width),
                                height = COALESCE(?16, height),
                                orientation = COALESCE(?17, orientation),
                                gps_lat = COALESCE(?18, gps_lat),
                                gps_lon = COALESCE(?19, gps_lon),
                                duration_ms = COALESCE(?20, duration_ms),
                                fps = COALESCE(?21, fps),
                                updated_at = ?22
                             WHERE id = ?23 AND (
                                (?1 IS NOT NULL AND ?1 IS NOT captured_at) OR
                                (?2 IS NOT NULL AND ?2 IS NOT captured_subsec) OR
                                (?3 IS NOT NULL AND ?3 IS NOT camera_make) OR
                                (?4 IS NOT NULL AND ?4 IS NOT camera_model) OR
                                (?5 IS NOT NULL AND ?5 IS NOT camera_serial) OR
                                (?6 IS NOT NULL AND ?6 IS NOT lens_model_raw) OR
                                (?7 IS NOT NULL AND ?7 IS NOT lens_model) OR
                                (?8 IS NOT NULL AND ?8 IS NOT focal_length_mm) OR
                                (?9 IS NOT NULL AND ?9 IS NOT focal_length_35mm) OR
                                (?10 IS NOT NULL AND ?10 IS NOT f_number) OR
                                (?11 IS NOT NULL AND ?11 IS NOT shutter_speed_s) OR
                                (?12 IS NOT NULL AND ?12 IS NOT shutter_speed_str) OR
                                (?13 IS NOT NULL AND ?13 IS NOT iso) OR
                                (?14 IS NOT NULL AND ?14 IS NOT exposure_bias) OR
                                (?15 IS NOT NULL AND ?15 IS NOT width) OR
                                (?16 IS NOT NULL AND ?16 IS NOT height) OR
                                (?17 IS NOT NULL AND ?17 IS NOT orientation) OR
                                (?18 IS NOT NULL AND ?18 IS NOT gps_lat) OR
                                (?19 IS NOT NULL AND ?19 IS NOT gps_lon) OR
                                (?20 IS NOT NULL AND ?20 IS NOT duration_ms) OR
                                (?21 IS NOT NULL AND ?21 IS NOT fps)
                             )",
                        )?.execute(
                            params![
                                meta.captured_at.as_deref(),
                                meta.captured_subsec.as_deref(),
                                meta.camera_make.as_deref(),
                                meta.camera_model.as_deref(),
                                meta.camera_serial.as_deref(),
                                meta.lens_model_raw.as_deref(),
                                meta.lens_model.as_deref(),
                                meta.focal_length_mm,
                                meta.focal_length_35mm,
                                meta.f_number,
                                meta.shutter_speed_s,
                                meta.shutter_speed_str.as_deref(),
                                meta.iso,
                                meta.exposure_bias,
                                meta.width,
                                meta.height,
                                meta.orientation,
                                meta.gps_lat,
                                meta.gps_lon,
                                meta.duration_ms,
                                meta.fps,
                                now,
                                aid,
                            ],
                        )? > 0;
                    }
                    aid
                } else {
                    asset_created = true;
                    let public_id = Uuid::now_v7().to_string();
                    let meta = item.metadata.as_ref();
                    tx.prepare_cached(
                        "INSERT INTO assets (
                            public_id, captured_at, captured_subsec, camera_make, camera_model,
                            camera_serial, lens_model_raw, lens_model, focal_length_mm,
                            focal_length_35mm, f_number, shutter_speed_s, shutter_speed_str,
                            iso, exposure_bias, width, height, orientation, gps_lat, gps_lon,
                            duration_ms, fps, created_at, updated_at
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                            ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?23
                         )",
                    )?.execute(
                        params![
                            public_id,
                            meta.and_then(|m| m.captured_at.as_deref()),
                            meta.and_then(|m| m.captured_subsec.as_deref()),
                            meta.and_then(|m| m.camera_make.as_deref()),
                            meta.and_then(|m| m.camera_model.as_deref()),
                            meta.and_then(|m| m.camera_serial.as_deref()),
                            meta.and_then(|m| m.lens_model_raw.as_deref()),
                            meta.and_then(|m| m.lens_model.as_deref()),
                            meta.and_then(|m| m.focal_length_mm),
                            meta.and_then(|m| m.focal_length_35mm),
                            meta.and_then(|m| m.f_number),
                            meta.and_then(|m| m.shutter_speed_s),
                            meta.and_then(|m| m.shutter_speed_str.as_deref()),
                            meta.and_then(|m| m.iso),
                            meta.and_then(|m| m.exposure_bias),
                            meta.and_then(|m| m.width),
                            meta.and_then(|m| m.height),
                            meta.and_then(|m| m.orientation),
                            meta.and_then(|m| m.gps_lat),
                            meta.and_then(|m| m.gps_lon),
                            meta.and_then(|m| m.duration_ms),
                            meta.and_then(|m| m.fps),
                            now,
                        ],
                    )?;
                    tx.last_insert_rowid()
                };
                Some(resolved)
            };

            // 4. Upsert physical file record (sets both last_seen_at and last_verified_at since content was hashed)
            // A verified file still needs fresh timestamps. Keep indexed columns
            // out of SET when their effective values did not change.
            let existing = tx.prepare_cached(
                "SELECT id, (file_name, file_stem, ext, byte_size, mtime_ns, ctime_ns,
                             content_id, asset_id, role, presence)
                         IS (?3, ?4, ?5, ?6, ?7, ?8, ?9, COALESCE(asset_id, ?10), ?11, 'present')
                 FROM files WHERE storage_id = ?1 AND rel_path = ?2",
            )?.query_row(
                params![
                    item.storage_id, item.rel_path, item.file_name, item.file_stem,
                    item.ext, item.byte_size as i64, item.mtime_ns, item.ctime_ns,
                    content_id, asset_id, item.role.as_str(),
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            ).optional()?;

            if let Some((id, true)) = existing {
                tx.prepare_cached(
                    "UPDATE files SET last_seen_scan_id = ?1, last_seen_at = ?2,
                         last_verified_at = ?2, updated_at = ?2 WHERE id = ?3",
                )?.execute(params![scan_run_id, now, id])?;
                updated += 1;
            } else if let Some((id, false)) = existing {
                placement_changed = true;
                tx.prepare_cached(
                    "UPDATE files SET
                        file_name = ?1,
                        file_stem = ?2,
                        ext = ?3,
                        byte_size = ?4,
                        mtime_ns = ?5,
                        ctime_ns = ?6,
                        content_id = ?7,
                        asset_id = COALESCE(asset_id, ?8),
                        role = ?9,
                        presence = 'present',
                        last_seen_scan_id = ?10,
                        last_seen_at = ?11,
                        last_verified_at = ?11,
                        updated_at = ?11
                     WHERE id = ?12",
                )?.execute(
                    params![
                        item.file_name,
                        item.file_stem,
                        item.ext,
                        item.byte_size as i64,
                        item.mtime_ns,
                        item.ctime_ns,
                        content_id,
                        asset_id,
                        item.role.as_str(),
                        scan_run_id,
                        now,
                        id,
                    ],
                )?;
                updated += 1;
            } else {
                tx.prepare_cached(
                    "INSERT INTO files (
                        storage_id, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                        role, presence, last_seen_scan_id, last_seen_at, last_verified_at,
                        created_at, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'present', ?12, ?13, ?13, ?13, ?13
                     )",
                )?.execute(
                    params![
                        item.storage_id,
                        item.rel_path,
                        item.file_name,
                        item.file_stem,
                        item.ext,
                        item.byte_size as i64,
                        item.mtime_ns,
                        item.ctime_ns,
                        content_id,
                        asset_id,
                        item.role.as_str(),
                        scan_run_id,
                        now,
                    ],
                )?;
                added += 1;
            }
        }

        placement_changed |= added > 0;
        if asset_created || (placement_changed && metadata_changed) {
            bump_catalog_generation_conn(&tx)?;
        } else if placement_changed {
            advance_summaries(&tx, SummaryChange::Placement)?;
        } else if metadata_changed {
            advance_summaries(&tx, SummaryChange::Metadata)?;
        }
        tx.commit()?;
        Ok((added, updated))
    }

    pub fn mark_unseen_as_missing(&self, storage_id: &str, scan_run_id: i64) -> DbResult<u64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE files SET presence = 'missing', updated_at = ?1
             WHERE storage_id = ?2 AND presence = 'present'
               AND (last_seen_scan_id IS NULL OR last_seen_scan_id != ?3)",
            params![now, storage_id, scan_run_id],
        )?;
        if n > 0 {
            advance_summaries(&tx, SummaryChange::Placement)?;
        }
        tx.commit()?;
        Ok(n as u64)
    }

    /// Pair high-confidence RAW + JPEG/HEIF files within a storage into a single logical Asset.
    ///
    /// Rules (Fail Closed / never merge when ambiguous):
    /// - Same directory OR sibling `RAW` / `JPEG` (`JPG`) directories under the same parent.
    /// - Case-insensitive `file_stem` match.
    /// - Both files have non-null identical `captured_at`.
    /// - If both have `camera_model`, `camera_serial`, or `captured_subsec`, they must match.
    /// - Exactly 1 RAW asset and 1 Image asset must match for a given bucket; otherwise skipped.
    pub fn pair_raw_jpeg_assets(&mut self, storage_id: &str) -> DbResult<PairReport> {
        #[derive(Debug, Clone)]
        struct Candidate {
            asset_id: i64,
            media_kind: String,
            captured_at: Option<String>,
            captured_subsec: Option<String>,
            camera_model: Option<String>,
            camera_serial: Option<String>,
            priority_score: i64,
        }

        // Keep the structural scan, metadata reads and merges on one snapshot.
        let tx = self.conn.transaction()?;
        let mut buckets: HashMap<(String, String), (Vec<Candidate>, Vec<Candidate>)> = HashMap::new();
        {
            let ids = pairing_candidate_ids(&tx, storage_id)?;
            let source = if ids.is_some() { "f.id = ?1" } else { "f.storage_id = ?1" };
            let mut stmt = tx.prepare(&format!(
                "SELECT f.asset_id, c.media_kind, f.rel_path, f.file_stem,
                        a.captured_at, a.captured_subsec, a.camera_model, a.camera_serial,
                        (CASE WHEN a.rating > 0 OR a.pick_status != 'unreviewed' OR a.is_favorite != 0 OR a.hot_pinned != 0 THEN 1 ELSE 0 END)
                 FROM files f
                 JOIN contents c ON c.id = f.content_id
                 JOIN assets a ON a.id = f.asset_id
                 WHERE {source}
                   AND f.presence = 'present'
                   AND c.media_kind IN ('raw', 'image')",
            ))?;
            let mut collect = |mut rows: rusqlite::Rows<'_>| -> DbResult<()> {
                while let Some(r) = rows.next()? {
                    let cand = Candidate {
                        asset_id: r.get(0)?,
                        media_kind: r.get(1)?,
                        captured_at: r.get(4)?,
                        captured_subsec: r.get(5)?,
                        camera_model: r.get(6)?,
                        camera_serial: r.get(7)?,
                        priority_score: r.get(8)?,
                    };
                    let folder_key = pairing_folder_key(&r.get::<_, String>(2)?, &cand.media_kind);
                    let stem_key = r.get::<_, String>(3)?.to_ascii_lowercase();
                    let entry = buckets.entry((folder_key, stem_key)).or_default();
                    if cand.media_kind == "raw" {
                        entry.0.push(cand);
                    } else {
                        entry.1.push(cand);
                    }
                }
                Ok(())
            };
            if let Some(ids) = ids {
                for id in ids {
                    collect(stmt.query([id])?)?;
                }
            } else {
                collect(stmt.query([storage_id])?)?;
            }
        }

        let mut report = PairReport::default();
        let mut merges: Vec<(i64, i64)> = Vec::new(); // (keep_asset_id, absorb_asset_id)

        for (_key, (raws, images)) in buckets {
            if raws.is_empty() || images.is_empty() {
                continue;
            }
            // Must be unambiguous 1-to-1 within this folder+stem bucket
            if raws.len() != 1 || images.len() != 1 {
                report.ambiguous_skipped += 1;
                continue;
            }
            let r = &raws[0];
            let i = &images[0];
            if r.asset_id == i.asset_id {
                continue; // Already merged
            }

            // Require non-null identical captured_at
            let (Some(r_dt), Some(i_dt)) = (&r.captured_at, &i.captured_at) else {
                report.ambiguous_skipped += 1;
                continue;
            };
            if r_dt != i_dt {
                report.ambiguous_skipped += 1;
                continue;
            }

            // If both sides have camera_model / camera_serial / captured_subsec, they must match
            if !opt_eq_ci_if_both(&r.camera_model, &i.camera_model)
                || !opt_serial_eq_if_both(&r.camera_serial, &i.camera_serial)
                || !opt_subsec_eq_if_both(&r.captured_subsec, &i.captured_subsec)
            {
                report.ambiguous_skipped += 1;
                continue;
            }

            // Prefer asset with user curation (rating/pick/favorite/pin), then smaller id for determinism
            let (keep, absorb) = if r.priority_score > i.priority_score
                || (r.priority_score == i.priority_score && r.asset_id < i.asset_id)
            {
                (r.asset_id, i.asset_id)
            } else {
                (i.asset_id, r.asset_id)
            };
            merges.push((keep, absorb));
        }

        if merges.is_empty() {
            return Ok(report);
        }

        let now = Utc::now().to_rfc3339();
        for (keep, absorb) in merges {
            // Backfill any NULL metadata on the surviving asset from the absorbed asset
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
                    updated_at = ?3
                 WHERE id = ?1",
                params![keep, absorb, now],
            )?;

            // Re-point all files (across all storages, including NAS backups) from absorb -> keep
            tx.execute(
                "UPDATE files SET asset_id = ?1, updated_at = ?3 WHERE asset_id = ?2",
                params![keep, absorb, now],
            )?;

            // Re-point audit journal, quarantine & trash records so FK constraints and Asset identity stay intact
            tx.execute(
                "UPDATE operation_journal SET asset_id = ?1 WHERE asset_id = ?2",
                params![keep, absorb],
            )?;
            tx.execute(
                "UPDATE quarantine_records SET asset_id = ?1 WHERE asset_id = ?2",
                params![keep, absorb],
            )?;
            tx.execute(
                "UPDATE trash_records SET asset_id = ?1 WHERE asset_id = ?2",
                params![keep, absorb],
            )?;

            // Delete the absorbed asset only if nothing still references it
            tx.execute(
                "DELETE FROM assets
                 WHERE id = ?1
                   AND NOT EXISTS (SELECT 1 FROM files WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM operation_journal WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM quarantine_records WHERE asset_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM trash_records WHERE asset_id = ?1)",
                params![absorb],
            )?;

            report.pairs_merged += 1;
        }
        if report.pairs_merged > 0 {
            advance_summaries(&tx, SummaryChange::AssetMerge)?;
        }
        tx.commit()?;

        Ok(report)
    }

    /// Link unattached sidecar files (`.xmp`, `.thm`) within a storage to their parent logical Asset
    /// in the same directory.
    ///
    /// Rules (Fail Closed):
    /// - Same directory (case-insensitive on Windows).
    /// - Case-insensitive match between `sidecar_parent_stem(sidecar.file_name)` and parent `file_stem`.
    /// - Links when all matching parent files resolve to exactly ONE distinct `asset_id`
    ///   (e.g. a single RAW/Video or a paired RAW+JPEG sharing the same `asset_id`).
    /// - For `.thm` sidecars specifically, when multiple distinct `asset_id`s share the stem
    ///   (e.g. camera-original `MVI_4687.MOV` alongside transcoded `MVI_4687.mp4`), prefer
    ///   camera-original non-exported formats (RAW, `.mov`, `.avi`) if they resolve to a unique
    ///   `asset_id`.
    /// - Orphaned or still-ambiguous sidecars remain `asset_id = NULL` (never creating bogus Assets).
    pub fn link_sidecar_files(&mut self, storage_id: &str) -> DbResult<SidecarLinkReport> {
        let unlinked: Vec<(i64, String, String, String, Option<i64>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, rel_path, file_name, ext, content_id
                 FROM files
                 WHERE storage_id = ?1
                   AND presence = 'present'
                   AND role = 'sidecar'
                   AND asset_id IS NULL",
            )?;
            let rows = stmt.query_map(params![storage_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        if unlinked.is_empty() {
            return Ok(SidecarLinkReport::default());
        }

        // Index parent assets by (dir_key, lowercase_stem) -> SidecarParentBucket
        let mut parent_map: HashMap<(String, String), SidecarParentBucket> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT rel_path, file_stem, asset_id, ext, role
                 FROM files
                 WHERE storage_id = ?1
                   AND presence = 'present'
                   AND role != 'sidecar'
                   AND asset_id IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![storage_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for row in rows {
                let (rel_path, stem, aid, ext, role) = row?;
                let key = (dir_key(&rel_path), stem.to_ascii_lowercase());
                parent_map.entry(key).or_default().record(aid, &ext, &role);
            }
        }

        // Resolve candidate parent for each unlinked sidecar first, and collect content_ids
        let mut resolved: Vec<(i64, String, Option<i64>, Option<i64>)> =
            Vec::with_capacity(unlinked.len());
        let mut content_ids: HashSet<i64> = HashSet::new();
        for (file_id, rel_path, file_name, sidecar_ext, content_id) in unlinked {
            let candidate = sidecar_parent_stem(&file_name).and_then(|parent_stem| {
                let key = (dir_key(&rel_path), parent_stem.to_ascii_lowercase());
                parent_map
                    .get(&key)
                    .and_then(|bucket| bucket.resolve_for_sidecar(&sidecar_ext))
            });
            if candidate.is_some() {
                if let Some(cid) = content_id {
                    content_ids.insert(cid);
                }
            }
            resolved.push((file_id, rel_path, content_id, candidate));
        }

        // Load existing non-null asset_ids across ALL storages for any involved content_id
        // so linking a sidecar copy can never split one content across multiple Assets.
        let mut existing_by_content: HashMap<i64, Vec<i64>> = HashMap::new();
        if !content_ids.is_empty() {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT asset_id
                 FROM files
                 WHERE content_id = ?1
                   AND asset_id IS NOT NULL
                 ORDER BY asset_id ASC",
            )?;
            for cid in content_ids {
                let aids: Vec<i64> = stmt
                    .query_map(params![cid], |r| r.get::<_, i64>(0))?
                    .collect::<Result<_, _>>()?;
                if !aids.is_empty() {
                    existing_by_content.insert(cid, aids);
                }
            }
        }

        // Also detect intra-call conflicts when two unlinked copies of the same content_id
        // in this storage resolve to different candidate asset_ids.
        let mut planned_by_content: HashMap<i64, Option<i64>> = HashMap::new();
        for &(_, _, content_id, candidate) in &resolved {
            if let (Some(cid), Some(cand_aid)) = (content_id, candidate) {
                planned_by_content
                    .entry(cid)
                    .and_modify(|slot| {
                        if *slot != Some(cand_aid) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(cand_aid));
            }
        }

        let mut updates: Vec<(i64, i64)> = Vec::new(); // (file_id, parent_asset_id)
        let mut report = SidecarLinkReport::default();

        for (file_id, rel_path, content_id, candidate) in resolved {
            let Some(parent_aid) = candidate else {
                report.unmatched_or_ambiguous += 1;
                continue;
            };
            if let Some(cid) = content_id {
                let mut conflicting: Vec<i64> = existing_by_content
                    .get(&cid)
                    .cloned()
                    .unwrap_or_default();
                let existing_conflict = conflicting.iter().any(|&aid| aid != parent_aid);
                let intra_conflict = matches!(planned_by_content.get(&cid), Some(None));
                if existing_conflict || intra_conflict {
                    if intra_conflict && !conflicting.contains(&parent_aid) {
                        conflicting.push(parent_aid);
                        conflicting.sort_unstable();
                    }
                    report.unmatched_or_ambiguous += 1;
                    report.conflicts.push(SidecarConflict {
                        file_id,
                        storage_id: storage_id.to_string(),
                        rel_path,
                        candidate_asset_id: parent_aid,
                        existing_asset_ids: conflicting,
                    });
                    continue;
                }
            }
            updates.push((file_id, parent_aid));
        }

        if updates.is_empty() {
            return Ok(report);
        }

        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE files SET asset_id = ?1, updated_at = ?2 WHERE id = ?3 AND asset_id IS NULL",
            )?;
            for (file_id, parent_aid) in updates {
                let n = stmt.execute(params![parent_aid, now, file_id])?;
                report.linked += n as u64;
            }
        }
        if report.linked > 0 {
            advance_summaries(&tx, SummaryChange::SidecarLink)?;
        }
        tx.commit()?;

        Ok(report)
    }

}

/// Fast O(1) indexed lookup for a confident RAW<->JPEG partner already present in the DB
/// (including earlier items in the same `upsert_scanned_batch` transaction).
/// Returns `Some(asset_id)` only when exactly one unambiguous partner matches.
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn find_in_batch_raw_jpeg_asset(
    tx: &rusqlite::Transaction<'_>,
    item: &UpsertFileInput,
) -> DbResult<Option<i64>> {
    let partner_kind = match item.media_kind {
        MediaKind::Raw => "image",
        MediaKind::Image => "raw",
        _ => return Ok(None),
    };
    let Some(meta) = item.metadata.as_ref() else {
        return Ok(None);
    };
    let Some(captured_at) = meta.captured_at.as_deref() else {
        return Ok(None);
    };

    let stem_upper = item.file_stem.to_ascii_uppercase();
    let stem_lower = item.file_stem.to_ascii_lowercase();
    let target_folder = pairing_folder_key(&item.rel_path, item.media_kind.as_str());

    let mut stmt = tx.prepare_cached(
        "SELECT f.asset_id, f.rel_path, a.camera_model, a.camera_serial, a.captured_subsec
         FROM files f
         JOIN contents c ON c.id = f.content_id
         JOIN assets a ON a.id = f.asset_id
         WHERE f.file_stem IN (?1, ?2, ?3)
           AND f.storage_id = ?4
           AND f.presence = 'present'
           AND c.media_kind = ?5
           AND a.captured_at = ?6",
    )?;

    let rows = stmt.query_map(
        params![
            item.file_stem,
            stem_upper,
            stem_lower,
            item.storage_id,
            partner_kind,
            captured_at,
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        },
    )?;

    let mut matched_asset_id: Option<i64> = None;
    for row in rows {
        let (aid, rel_path, cam, serial, subsec) = row?;
        if pairing_folder_key(&rel_path, partner_kind) != target_folder {
            continue;
        }
        if !opt_eq_if_both(&meta.camera_model, &cam)
            || !opt_eq_if_both(&meta.camera_serial, &serial)
            || !opt_eq_if_both(&meta.captured_subsec, &subsec)
        {
            continue;
        }
        match matched_asset_id {
            None => matched_asset_id = Some(aid),
            Some(prev) if prev == aid => {}
            Some(_) => return Ok(None), // Ambiguous: multiple distinct partner assets
        }
    }

    Ok(matched_asset_id)
}

#[cfg(any(test, feature = "legacy-benchmarks"))]
fn is_thm_camera_original_parent(ext: &str, role: &str) -> bool {
    if role.eq_ignore_ascii_case("exported") {
        return false;
    }
    let norm = ext.to_ascii_lowercase();
    let (kind, fmt) = classify_extension(&norm);
    kind == MediaKind::Raw || matches!(fmt, "mov" | "avi")
}

#[derive(Debug, Default, Clone, Copy)]
#[cfg(any(test, feature = "legacy-benchmarks"))]
struct SidecarParentBucket {
    /// `None` = no candidate seen, `Some(Some(aid))` = unique parent, `Some(None)` = ambiguous
    all: Option<Option<i64>>,
    /// Same tracking restricted to camera-original non-exported formats (RAW / MOV / AVI) for `.thm`.
    thm_original: Option<Option<i64>>,
}

#[cfg(any(test, feature = "legacy-benchmarks"))]
impl SidecarParentBucket {
    fn record(&mut self, aid: i64, ext: &str, role: &str) {
        Self::merge_slot(&mut self.all, aid);
        if is_thm_camera_original_parent(ext, role) {
            Self::merge_slot(&mut self.thm_original, aid);
        }
    }

    fn merge_slot(slot: &mut Option<Option<i64>>, aid: i64) {
        match slot {
            None => *slot = Some(Some(aid)),
            Some(Some(prev)) if *prev == aid => {}
            Some(_) => *slot = Some(None),
        }
    }

    fn resolve_for_sidecar(&self, sidecar_ext: &str) -> Option<i64> {
        if let Some(Some(aid)) = self.all {
            return Some(aid);
        }
        if sidecar_ext.eq_ignore_ascii_case(".thm") {
            if let Some(Some(aid)) = self.thm_original {
                return Some(aid);
            }
        }
        None
    }
}


/// Fast O(1) indexed lookup for a parent asset in the same directory when ingesting a sidecar.
/// Returns `Some(asset_id)` only if exactly one distinct parent asset matches (Fail Closed),
/// with camera-original format preference (RAW / `.mov` / `.avi`) for `.thm` disambiguation.
/// Also checks existing copies of the same `content_id` across storages and defers (`Ok(None)`)
/// if any existing copy is already linked to a different `asset_id`.
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn find_in_batch_sidecar_parent_asset(
    tx: &rusqlite::Transaction<'_>,
    item: &UpsertFileInput,
    content_id: i64,
) -> DbResult<Option<i64>> {
    let Some(parent_stem) = sidecar_parent_stem(&item.file_name) else {
        return Ok(None);
    };
    let stem_upper = parent_stem.to_ascii_uppercase();
    let stem_lower = parent_stem.to_ascii_lowercase();
    let target_dir = dir_key(&item.rel_path);

    let mut stmt = tx.prepare_cached(
        "SELECT asset_id, rel_path, ext, role
         FROM files
         WHERE file_stem IN (?1, ?2, ?3)
           AND storage_id = ?4
           AND presence = 'present'
           AND role != 'sidecar'
           AND asset_id IS NOT NULL",
    )?;
    let rows = stmt.query_map(
        params![parent_stem, stem_upper, stem_lower, item.storage_id],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;

    let mut bucket = SidecarParentBucket::default();
    for row in rows {
        let (aid, rel_path, ext, role) = row?;
        if dir_key(&rel_path) != target_dir {
            continue;
        }
        bucket.record(aid, &ext, &role);
    }
    let Some(candidate_aid) = bucket.resolve_for_sidecar(&item.ext) else {
        return Ok(None);
    };

    // Fail Closed: never split one sidecar content_id across multiple distinct Assets
    let mut existing_stmt = tx.prepare_cached(
        "SELECT DISTINCT asset_id
         FROM files
         WHERE content_id = ?1
           AND asset_id IS NOT NULL",
    )?;
    let existing_rows = existing_stmt.query_map(params![content_id], |r| r.get::<_, i64>(0))?;
    for er in existing_rows {
        let existing_aid = er?;
        if existing_aid != candidate_aid {
            return Ok(None);
        }
    }
    Ok(Some(candidate_aid))
}


/// A conservative first pass over files only. Without knowing the media kind,
/// strip every trailing split-folder component so any two exact keys that can
/// match are in the same coarse group (including nested RAW/JPEG folders).
/// Keep every group of three or more: even one asset may be ambiguous.
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn pairing_candidate_ids(conn: &Connection, storage_id: &str) -> DbResult<Option<Vec<i64>>> {
    use std::collections::hash_map::Entry;

    // Retain at most two IDs per group. Once a group needs an exact check,
    // append its remaining files directly to the shared candidate list.
    enum Group {
        Single { file: i64, asset: i64 },
        Paired(i64, i64),
        Selected,
    }
    let mut groups = HashMap::new();
    let mut ids = Vec::new();
    // Without the storage index SQLite may walk every present file across
    // all storages to satisfy content_id IS NOT NULL.
    let mut stmt = conn.prepare(
        "SELECT id, asset_id, rel_path, file_stem FROM files INDEXED BY idx_files_storage_presence
         WHERE storage_id = ? AND presence = 'present'
           AND asset_id IS NOT NULL AND content_id IS NOT NULL",
    )?;
    let mut rows = stmt.query([storage_id])?;
    let mut total = 0;
    while let Some(row) = rows.next()? {
        let mut folder = dir_key(&row.get::<_, String>(2)?);
        loop {
            let leaf = folder.rsplit('/').next().unwrap_or_default();
            if !["raw", "jpeg", "jpg"].iter().any(|s| leaf.eq_ignore_ascii_case(s)) {
                break;
            }
            folder.truncate(folder.rfind('/').unwrap_or(0));
        }
        let mut stem: String = row.get(3)?;
        stem.make_ascii_lowercase();
        let file = row.get(0)?;
        let asset: i64 = row.get(1)?;
        total += 1;
        let group = match groups.entry((folder, stem)) {
            Entry::Vacant(slot) => {
                slot.insert(Group::Single { file, asset });
                continue;
            }
            Entry::Occupied(slot) => slot.into_mut(),
        };
        match *group {
            Group::Single { file: first, asset: prior } if prior == asset => {
                *group = Group::Paired(first, file);
            }
            Group::Single { file: first, .. } => {
                ids.extend([first, file]);
                *group = Group::Selected;
            }
            Group::Paired(first, second) => {
                ids.extend([first, second, file]);
                *group = Group::Selected;
            }
            Group::Selected => ids.push(file),
        }
    }
    // Prefer the original sequential sweep to many random lookups on a
    // largely unpaired storage.
    if ids.len() > total / 4 {
        return Ok(None);
    }
    ids.sort_unstable();
    Ok(Some(ids))
}

/// Normalize parent directory for RAW+JPEG pairing.
/// Supports both same-directory pairs (`2026/2026_11_24/IMG_0001.{CR3,JPG}`)
/// and legacy sibling `RAW/` + `JPEG/` (`JPG/`) folders (`2015/08_10/RAW/IMG_0001.CR2` + `2015/08_10/JPEG/IMG_0001.JPG`).
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn pairing_folder_key(rel_path: &str, media_kind: &str) -> String {
    let dir = match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    };
    let (parent, leaf) = match dir.rfind('/') {
        Some(idx) => (&dir[..idx], &dir[idx + 1..]),
        None => ("", dir),
    };
    let leaf_lower = leaf.to_ascii_lowercase();
    let is_split_dir = (media_kind == "raw" && leaf_lower == "raw")
        || (media_kind == "image" && (leaf_lower == "jpeg" || leaf_lower == "jpg"));

    let chosen = if is_split_dir { parent } else { dir };
    if cfg!(windows) {
        chosen.to_ascii_lowercase()
    } else {
        chosen.to_string()
    }
}


impl Catalog {
    pub fn load_scan_index(&self, storage_id: &str) -> DbResult<ScanIndex> {
        // Read in rowid order within this storage, then sort the offsets
        // in place. Ordering by path in SQLite can cause random table reads.
        let mut stmt = self.inner.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id IS NOT NULL
             FROM files
             WHERE storage_key = (SELECT storage_key FROM storage_config WHERE id=?1) AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let mut rows = stmt.query([storage_id])?;
        let mut index = ScanIndex::default();
        while let Some(row) = rows.next()? {
            index.registered += 1;
            if !row.get::<_, bool>(4)? {
                continue; // A file without a Content must be processed again.
            }
            let start = index.paths.len();
            index.paths.push_str(&row.get::<_, String>(1)?);
            index.entries.push(ScanEntry {
                path: start..index.paths.len(),
                file_id: row.get(0)?,
                byte_size: row.get::<_, i64>(2)? as u64,
                mtime_ns: row.get(3)?,
            });
        }
        let paths = &index.paths;
        index.entries.sort_unstable_by(|a, b| paths[a.path.clone()].cmp(&paths[b.path.clone()]));
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wing_photovault_core::model::{AccessMode, BackupMode, MediaType, StorageTier};

    #[test]
    fn size_probes_require_a_present_copy_and_keep_unknown_partials() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(512).unwrap();
        db.conn.execute_batch(
            "UPDATE contents SET byte_size = 100, partial_hash = 'other';
             UPDATE contents SET partial_hash = 'target' WHERE id = 1;
             UPDATE contents SET byte_size = 200, partial_hash = NULL WHERE id = 2;
             UPDATE files SET presence = 'missing' WHERE content_id IN (1, 2);",
        ).unwrap();

        for analyze in [false, true] {
            if analyze {
                db.conn.execute_batch("ANALYZE").unwrap();
            }
            assert!(db.has_present_content_size(100).unwrap());
            assert!(db.has_present_content_size_and_partial(100, "other").unwrap());
            assert!(!db.has_present_content_size_and_partial(100, "target").unwrap());
            assert!(!db.has_present_content_size(200).unwrap());
            assert!(!db.has_present_content_size_and_partial(200, "any").unwrap());
            assert!(!db.has_present_content_size(300).unwrap());
            assert!(!db.has_present_content_size_and_partial(300, "other").unwrap());

            db.conn.execute_batch(
                "UPDATE files SET presence = 'present' WHERE content_id IN (1, 2);",
            ).unwrap();
            assert!(db.has_present_content_size_and_partial(100, "target").unwrap());
            assert!(!db.has_present_content_size_and_partial(100, "absent").unwrap());
            assert!(db.has_present_content_size(200).unwrap());
            assert!(db.has_present_content_size_and_partial(200, "any").unwrap());
            db.conn.execute_batch(
                "UPDATE files SET presence = 'missing' WHERE content_id IN (1, 2);",
            ).unwrap();
        }
    }

    #[test]
    fn shares_content_and_asset_across_hot_and_backup_storages() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("main-pc", "Main PC", "windows").unwrap();
        db.upsert_host("eagle", "Eagle NAS", "freebsd").unwrap();

        let hot = StorageConfig {
            id: "ssd_hot_g".into(),
            root: PathBuf::from(r"G:\Photos"),
            media: MediaType::Nvme,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("pc-nvme-g".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas_win = StorageConfig {
            id: "nas_backup_eagle".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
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
        let mut nas_bsd = nas_win.clone();
        nas_bsd.root = PathBuf::from("/tank/photos");

        db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
            .unwrap();
        db.upsert_storage(&nas_win, "main-pc", StorageStatus::Online)
            .unwrap();
        // Same storage mounted on FreeBSD host under POSIX path
        db.upsert_storage(&nas_bsd, "eagle", StorageStatus::Online)
            .unwrap();

        let mount_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM storage_mounts WHERE storage_id = 'nas_backup_eagle'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mount_count, 2);

        let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();
        let run2 = db.start_scan_run(&nas_win.id, "incremental").unwrap();

        let item_hot = UpsertFileInput {
            storage_id: hot.id.clone(),
            rel_path: "2026/2026_11_24/100EOSR5/IMG_0001.CR3".into(),
            file_name: "IMG_0001.CR3".into(),
            file_stem: "IMG_0001".into(),
            ext: ".cr3".into(),
            byte_size: 42_000_000,
            mtime_ns: 1_700_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr3".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "abcdef1234567890".into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native-cr3".into(),
                camera_model: Some("Canon EOS R5".into()),
                lens_model: Some("RF200-800mm F6.3-9 IS USM".into()),
                captured_at: Some("2026-11-24T10:00:00".into()),
                ..Default::default()
            }),
        };

        let mut item_nas = item_hot.clone();
        item_nas.storage_id = nas_win.id.clone();
        item_nas.rel_path = "2026/11_24/RAW/IMG_0001.CR3".into();
        item_nas.role = FileRole::Backup;

        db.upsert_scanned_batch(&[item_hot], run1).unwrap();
        db.upsert_scanned_batch(&[item_nas], run2).unwrap();

        let stats = db.stats().unwrap();
        assert_eq!(stats.total_present_files, 2);
        assert_eq!(stats.total_contents, 1);
        assert_eq!(stats.total_assets, 1);
        assert_eq!(stats.backed_up_contents, 1);

        let rows = db.find(&FindFilter::default()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].asset_public_id.is_some());
        assert_eq!(rows[0].asset_public_id, rows[1].asset_public_id);
    }

    #[test]
    fn scan_index_matches_legacy_signatures_and_rejects_changed_files() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(60).unwrap();
        db.conn.execute_batch(
            "UPDATE files SET rel_path = '日本語/撮影.jpg' WHERE id = 1;
             UPDATE files SET rel_path = '日本語/撮影.JPG' WHERE id = 2;
             UPDATE files SET content_id = NULL WHERE id = 5;
             UPDATE files SET presence = 'missing' WHERE id = 6;
             UPDATE files SET role = 'quarantined' WHERE id = 9;
             UPDATE files SET role = 'deleted' WHERE id = 10;
             UPDATE files SET role = 'trashed' WHERE id = 13;"
        ).unwrap();
        for storage in ["ssd_hot_bench", "nas_backup_bench", "absent"] {
            let old = db.load_storage_file_index(storage).unwrap();
            let index = db.load_scan_index(storage).unwrap();
            assert_eq!(db.scan_file_count(storage).unwrap(), old.len());
            assert_eq!(index.registered_count(), old.len());
            assert_eq!(index.entries.len(), old.values().filter(|s| s.content_id.is_some()).count());
            for (path, sig) in old {
                assert_eq!(
                    index.unchanged_id(&path, sig.byte_size, sig.mtime_ns),
                    sig.content_id.map(|_| sig.file_id)
                );
                assert_eq!(index.unchanged_id(&path, sig.byte_size + 1, sig.mtime_ns), None);
                assert_eq!(index.unchanged_id(&path, sig.byte_size, sig.mtime_ns + 1), None);
            }
            assert_eq!(index.unchanged_id("日本語/撮影.jpG", 0, 0), None);
        }
    }

    #[test]
    fn touch_unchanged_preserves_last_verified_at() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("main-pc", "Main PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot_g".into(),
            root: PathBuf::from(r"G:\Photos"),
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
        db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();

        let item = UpsertFileInput {
            storage_id: hot.id.clone(),
            rel_path: "a.jpg".into(),
            file_name: "a.jpg".into(),
            file_stem: "a".into(),
            ext: ".jpg".into(),
            byte_size: 100,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "00112233".into(),
            partial_hash: None,
            metadata: None,
        };
        db.upsert_scanned_batch(&[item], run1).unwrap();

        let (fid, verified_before): (i64, String) = db
            .conn
            .query_row(
                "SELECT id, last_verified_at FROM files WHERE rel_path = 'a.jpg'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        let run2 = db.start_scan_run(&hot.id, "incremental").unwrap();
        db.touch_unchanged_files(&[fid], run2).unwrap();

        let verified_after: String = db
            .conn
            .query_row(
                "SELECT last_verified_at FROM files WHERE id = ?1",
                params![fid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(verified_before, verified_after);
        db.mark_file_presence(fid, Presence::Missing).unwrap();
        db.refresh_standard_summaries().unwrap();
        assert_eq!(db.status().unwrap().total_missing_files, 1);
        db.touch_unchanged_files(&[fid], run2).unwrap();
        assert_eq!(db.status().unwrap().total_missing_files, 0);
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());
        let restored: (String, String) = db.conn.query_row(
            "SELECT presence, last_verified_at FROM files WHERE id = ?",
            [fid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(restored, ("present".into(), verified_before));
    }

    #[test]
    fn repeated_scan_keeps_asset_timestamp_but_records_verification_and_changes() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(2).unwrap();
        let mut item = UpsertFileInput {
            storage_id: "ssd_hot_bench".into(),
            rel_path: "repeat.jpg".into(),
            file_name: "repeat.jpg".into(),
            file_stem: "repeat".into(),
            ext: ".jpg".into(),
            byte_size: 100,
            mtime_ns: 123,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "feedbeef".into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                iso: Some(400),
                camera_model: Some("camera".into()),
                ..Default::default()
            }),
        };
        let run = db.start_scan_run(&item.storage_id, "ingest").unwrap();
        assert_eq!(db.upsert_scanned_batch(std::slice::from_ref(&item), run).unwrap(), (1, 0));
        db.conn.execute_batch(
            "UPDATE assets SET updated_at = 'old' WHERE camera_model = 'camera';
             UPDATE files SET last_verified_at = 'old' WHERE rel_path = 'repeat.jpg';
             CREATE TEMP TRIGGER detect_reindex BEFORE UPDATE OF content_id, role, presence ON files
             BEGIN SELECT RAISE(ABORT, 'unexpected indexed update'); END;"
        ).unwrap();
        let next = db.start_scan_run(&item.storage_id, "full").unwrap();
        db.refresh_standard_summaries().unwrap();
        let generation = db.catalog_generation().unwrap();
        item.metadata.as_mut().unwrap().camera_model = None;
        assert_eq!(db.upsert_scanned_batch(std::slice::from_ref(&item), next).unwrap(), (0, 1));
        assert_eq!(db.catalog_generation().unwrap(), generation);
        let observed: bool = db.conn.query_row(
            "SELECT a.updated_at = 'old' AND a.camera_model = 'camera'
                AND f.last_seen_scan_id = ? AND f.last_verified_at <> 'old'
                AND f.last_verified_at = f.last_seen_at
             FROM files f JOIN assets a ON a.id = f.asset_id WHERE f.rel_path = 'repeat.jpg'",
            [next], |r| r.get(0),
        ).unwrap();
        assert!(observed);
        db.conn.execute_batch("DROP TRIGGER detect_reindex").unwrap();
        item.metadata.as_mut().unwrap().camera_model = Some("replacement".into());
        db.upsert_scanned_batch(std::slice::from_ref(&item), next).unwrap();
        assert_eq!(db.catalog_generation().unwrap(), generation + 1);
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert!(db.read_summary_cache::<StatsReport>("stats:default").unwrap().is_none());
        db.refresh_standard_summaries().unwrap();
        assert_eq!(serde_json::to_value(db.stats().unwrap()).unwrap(),
            serde_json::to_value(db.stats_filtered_uncached(&StatsFilter::default()).unwrap()).unwrap());
        item.metadata.as_mut().unwrap().iso = Some(800);
        item.ctime_ns = Some(456);
        assert_eq!(db.upsert_scanned_batch(&[item], next).unwrap(), (0, 1));
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_none());
        let changed: bool = db.conn.query_row(
            "SELECT a.iso = 800 AND a.updated_at <> 'old' AND f.ctime_ns = 456
             FROM files f JOIN assets a ON a.id = f.asset_id WHERE f.rel_path = 'repeat.jpg'",
            [], |r| r.get(0),
        ).unwrap();
        assert!(changed);
    }

    #[test]
    fn pairing_reopens_a_paired_group_when_a_third_file_arrives() {
        let mut db = Database::open_in_memory().unwrap();
        db.seed_synthetic_benchmark(120).unwrap();
        let storage = "ssd_hot_bench";
        db.conn.execute_batch(
            "UPDATE files SET file_stem = 'Photo', rel_path = 'folder/' || id || '.jpg'
             WHERE id IN (1, 2, 5, 6);"
        ).unwrap();
        assert_eq!(pairing_candidate_ids(&db.conn, storage).unwrap(), Some(vec![1, 2, 5, 6]));
        let report = db.pair_raw_jpeg_assets(storage).unwrap();
        assert_eq!((report.pairs_merged, report.ambiguous_skipped), (0, 1));
    }

    #[test]
    fn pairing_rechecks_ambiguous_groups_and_merges_after_removal() {
        // The same group triggers the full sweep in a small catalog and
        // targeted metadata reads when most other files are already paired.
        for count in [8, 120] {
            let mut db = Database::open_in_memory().unwrap();
            db.seed_synthetic_benchmark(count).unwrap();
            let storage = "ssd_hot_bench";
            db.conn.execute_batch(
                "UPDATE assets SET camera_model = 'Demo', captured_at = '2025-01-01'
                   WHERE id IN (1, 2);
                 UPDATE assets SET rating = 5 WHERE id = 2;
                 UPDATE files SET rel_path = 'trip/RAW/RAW/A.cr2', file_stem = 'A'
                   WHERE id = 1;
                 UPDATE files SET rel_path = 'trip/RAW/Jpg/a.jpg', file_stem = 'a',
                    asset_id = 2 WHERE id = 2;
                 UPDATE files SET rel_path = 'trip/RAW/RAW/A.cr3', file_stem = 'A',
                    asset_id = 1 WHERE id = 5;"
            ).unwrap();
            let ids = pairing_candidate_ids(&db.conn, storage).unwrap();
            if count == 8 {
                assert!(ids.is_none());
            } else {
                assert_eq!(ids, Some(vec![1, 2, 5]));
            }
            let ambiguous = db.pair_raw_jpeg_assets(storage).unwrap();
            assert_eq!((ambiguous.pairs_merged, ambiguous.ambiguous_skipped), (0, 1));

            db.mark_file_presence(5, Presence::Missing).unwrap();
            db.refresh_standard_summaries().unwrap();
            let paired = db.pair_raw_jpeg_assets(storage).unwrap();
            assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
            assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_none());
            assert_eq!((paired.pairs_merged, paired.ambiguous_skipped), (1, 0));
            let kept: i64 = db.conn.query_row(
                "SELECT count(*) FROM files WHERE id IN (1, 2, 5) AND asset_id = 2",
                [], |r| r.get(0),
            ).unwrap();
            assert_eq!(kept, 3);
            assert_eq!(pairing_candidate_ids(&db.conn, storage).unwrap(), Some(vec![]));
            assert_eq!(db.pair_raw_jpeg_assets(storage).unwrap().pairs_merged, 0);
        }
    }

    #[test]
    fn pairs_same_dir_and_sibling_raw_jpeg_and_rejects_mismatches() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("main-pc", "Main PC", "windows").unwrap();
        let hot = StorageConfig {
            id: "ssd_hot_g".into(),
            root: PathBuf::from(r"G:\Photos"),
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
        db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
            .unwrap();
        let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();

        let make_item = |rel_path: &str,
                         stem: &str,
                         ext: &str,
                         kind: MediaKind,
                         fmt: &str,
                         hash: &str,
                         dt: Option<&str>,
                         cam: Option<&str>,
                         lens: Option<&str>| UpsertFileInput {
            storage_id: hot.id.clone(),
            rel_path: rel_path.into(),
            file_name: format!("{stem}{ext}"),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 1000,
            mtime_ns: 1000,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: dt.map(|d| ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some(d.into()),
                camera_model: cam.map(String::from),
                lens_model: lens.map(String::from),
                ..Default::default()
            }),
        };

        let items = vec![
            // Pair 1: same directory (CR3 missing lens, JPG has lens -> backfill)
            make_item(
                "2026/2026_11_22/1M5A1060.CR3",
                "1M5A1060",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                "h1",
                Some("2026-11-22T11:58:45"),
                Some("Canon EOS R5m2"),
                None,
            ),
            make_item(
                "2026/2026_11_22/1M5A1060.JPG",
                "1M5A1060",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h2",
                Some("2026-11-22T11:58:45"),
                Some("Canon EOS R5m2"),
                Some("RF200-800mm F6.3-9 IS USM"),
            ),
            // Pair 2: legacy sibling RAW/ and JPEG/ directories
            make_item(
                "2015/08_10/RAW/IMG_0002.CR2",
                "IMG_0002",
                ".cr2",
                MediaKind::Raw,
                "cr2",
                "h3",
                Some("2015-08-10T09:00:00"),
                Some("Canon EOS 7D Mark II"),
                Some("EF100-400mm"),
            ),
            make_item(
                "2015/08_10/JPEG/IMG_0002.JPG",
                "IMG_0002",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h4",
                Some("2015-08-10T09:00:00"),
                Some("Canon EOS 7D Mark II"),
                Some("EF100-400mm"),
            ),
            // Mismatch 1: different camera models -> must NOT pair
            make_item(
                "2026/2026_11_22/IMG_9999.CR3",
                "IMG_9999",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                "h5",
                Some("2026-11-22T12:00:00"),
                Some("Canon EOS R5"),
                None,
            ),
            make_item(
                "2026/2026_11_22/IMG_9999.JPG",
                "IMG_9999",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h6",
                Some("2026-11-22T12:00:00"),
                Some("Canon EOS R6"),
                None,
            ),
            // Mismatch 2: missing EXIF date on CRW -> must NOT pair
            make_item(
                "2004/2004_05_01/CRW_0010.CRW",
                "CRW_0010",
                ".crw",
                MediaKind::Raw,
                "crw",
                "h7",
                None,
                None,
                None,
            ),
            make_item(
                "2004/2004_05_01/CRW_0010.JPG",
                "CRW_0010",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                "h8",
                Some("2004-05-01T10:00:00"),
                Some("Canon EOS 10D"),
                None,
            ),
        ];

        db.upsert_scanned_batch(&items, run1).unwrap();
        // In-batch pairing already merged Pair 1 (same dir) and Pair 2 (sibling RAW/JPEG)
        // while keeping the 2 mismatches separate: 8 files -> 6 logical assets immediately!
        let st_immediate = db.stats().unwrap();
        assert_eq!(st_immediate.total_present_files, 8);
        assert_eq!(st_immediate.total_contents, 8);
        assert_eq!(st_immediate.total_assets, 6);

        // Post-scan sweep is idempotent and reports 0 additional merges
        let rep = db.pair_raw_jpeg_assets(&hot.id).unwrap();
        assert_eq!(rep.pairs_merged, 0);
        assert_eq!(rep.ambiguous_skipped, 2);

        let st = db.stats().unwrap();
        assert_eq!(st.total_present_files, 8);
        assert_eq!(st.total_contents, 8); // RAW and JPEG remain distinct contents
        assert_eq!(st.total_assets, 6); // 8 - 2 merged = 6 logical assets

        // Verify lens backfill on Pair 1
        let pair1_rows = db
            .find(&FindFilter {
                lens: Some("RF200-800".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pair1_rows.len(), 2);
        assert_eq!(pair1_rows[0].asset_id, pair1_rows[1].asset_id);

        // Idempotent second run
        let rep2 = db.pair_raw_jpeg_assets(&hot.id).unwrap();
        assert_eq!(rep2.pairs_merged, 0);
    }

    #[test]
    fn links_sidecars_to_parent_assets_without_inflating_asset_count() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let st = StorageConfig {
            id: "ssd_hot".into(),
            root: PathBuf::from(r"G:\Photos"),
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
        db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
        let run1 = db.start_scan_run(&st.id, "incremental").unwrap();

        let make = |rel: &str,
                    name: &str,
                    stem: &str,
                    ext: &str,
                    kind: MediaKind,
                    fmt: &str,
                    role: FileRole,
                    hash: &str| UpsertFileInput {
            storage_id: st.id.clone(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 100,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: if role == FileRole::Sidecar {
                None
            } else {
                Some(ExtractedMetadata {
                    extractor: "native".into(),
                    captured_at: Some("2026-11-24T10:00:00".into()),
                    camera_model: Some("Canon EOS R5m2".into()),
                    duration_ms: if kind == MediaKind::Video {
                        Some(12_340)
                    } else {
                        None
                    },
                    fps: if kind == MediaKind::Video {
                        Some(59.94)
                    } else {
                        None
                    },
                    ..Default::default()
                })
            },
        };

        // Sidecar ingested BEFORE its parent CR3 (tests post-scan link_sidecar_files)
        // plus double-extension `.CR3.xmp`, CRW `.THM`, a video, and an orphan `.xmp`.
        let items = vec![
            make(
                "2026/IMG_0001.xmp",
                "IMG_0001.xmp",
                "IMG_0001",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "s1",
            ),
            make(
                "2026/IMG_0001.CR3",
                "IMG_0001.CR3",
                "IMG_0001",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "r1",
            ),
            make(
                "2026/IMG_0001.CR3.xmp",
                "IMG_0001.CR3.xmp",
                "IMG_0001.CR3",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "s2",
            ),
            make(
                "2004/CRW_0010.CRW",
                "CRW_0010.CRW",
                "CRW_0010",
                ".crw",
                MediaKind::Raw,
                "crw",
                FileRole::Original,
                "r2",
            ),
            make(
                "2004/CRW_0010.THM",
                "CRW_0010.THM",
                "CRW_0010",
                ".thm",
                MediaKind::Other,
                "thm",
                FileRole::Sidecar,
                "s3",
            ),
            make(
                "2026/MVI_0001.MP4",
                "MVI_0001.MP4",
                "MVI_0001",
                ".mp4",
                MediaKind::Video,
                "mp4",
                FileRole::Original,
                "v1",
            ),
            make(
                "2026/ORPHAN.xmp",
                "ORPHAN.xmp",
                "ORPHAN",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "s4",
            ),
        ];
        db.upsert_scanned_batch(&items, run1).unwrap();

        // Sidecars must NEVER create standalone Assets: only CR3, CRW, MP4 = 3 logical assets
        let st_before = db.stats().unwrap();
        assert_eq!(st_before.total_assets, 3);
        assert_eq!(st_before.total_present_files, 7);

        // Post-scan link links IMG_0001.xmp (which arrived before CR3);
        // IMG_0001.CR3.xmp and CRW_0010.THM were already linked in-batch; ORPHAN.xmp stays NULL.
        db.refresh_standard_summaries().unwrap();
        db.write_summary_cache("stats:y=2026|c=|l=|se=0|x=", &42).unwrap();
        let link_rep = db.link_sidecar_files(&st.id).unwrap();
        assert!(db.read_summary_cache::<StatusReport>("status").unwrap().is_some());
        assert!(db.read_summary_cache::<StorageCoverageReport>("coverage").unwrap().is_some());
        assert_eq!(db.read_summary_cache::<i64>("stats:y=2026|c=|l=|se=0|x=").unwrap(), None);
        assert_eq!(link_rep.linked, 1);
        assert_eq!(link_rep.unmatched_or_ambiguous, 1);

        let cr3_aid: i64 = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/IMG_0001.CR3'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let xmp1_aid: Option<i64> = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/IMG_0001.xmp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let xmp2_aid: Option<i64> = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/IMG_0001.CR3.xmp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let orphan_aid: Option<i64> = db
            .conn
            .query_row(
                "SELECT asset_id FROM files WHERE rel_path = '2026/ORPHAN.xmp'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(xmp1_aid, Some(cr3_aid));
        assert_eq!(xmp2_aid, Some(cr3_aid));
        assert_eq!(orphan_aid, None);

        // Video find row carries duration_ms & fps
        let videos = db
            .find(&FindFilter {
                format: Some("mp4".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].duration_ms, Some(12_340));
        assert_eq!(videos[0].fps, Some(59.94));
    }

    #[test]
    fn sidecar_parent_lookup_uses_storage_presence_stem_index() {
        let db = Database::open_in_memory().unwrap();
        let mut stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT asset_id, rel_path
                 FROM files
                 WHERE file_stem IN (?1, ?2, ?3)
                   AND storage_id = ?4
                   AND presence = 'present'
                   AND role != 'sidecar'
                   AND asset_id IS NOT NULL",
            )
            .unwrap();
        let details: Vec<String> = stmt
            .query_map(params!["IMG_0001", "IMG_0001", "img_0001", "nas"], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan = details.join("\n");
        assert!(
            plan.contains("idx_files_storage_presence_stem"),
            "expected idx_files_storage_presence_stem in query plan, got:\n{plan}"
        );
    }

    #[test]
    fn thm_sidecar_prefers_camera_original_and_fails_closed_when_ambiguous() {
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

        let mk = |rel: &str,
                  name: &str,
                  stem: &str,
                  ext: &str,
                  kind: MediaKind,
                  fmt: &str,
                  role: FileRole,
                  hash: &str| UpsertFileInput {
            storage_id: archive.id.clone(),
            rel_path: rel.into(),
            file_name: name.into(),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 4096,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: None,
        };

        // Case 1: MVI_4687.THM ingested BEFORE parents, with both MVI_4687.MOV and MVI_4687.mp4
        // Case 2: MVI_5000.MOV + MVI_5000.mp4 ingested BEFORE MVI_5000.THM (in-batch resolution)
        // Case 3: MVI_6000.MOV + MVI_6000.AVI + MVI_6000.THM (two camera-originals -> Fail Closed!)
        // Case 4: MVI_7000.MOV + MVI_7000.mp4 + MVI_7000.xmp (.xmp stays Fail Closed!)
        // Case 5: MVI_8000.mp4 + MVI_8000.THM (standalone mp4 -> links cleanly)
        // Case 6: CRW_9000.CRW + unpaired CRW_9000.JPG + CRW_9000.THM (.THM prefers RAW)
        let batch = vec![
            mk("2012/2012_02_12/movie/MVI_4687.THM", "MVI_4687.THM", "MVI_4687", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_4687"),
            mk("2012/2012_02_12/movie/MVI_4687.MOV", "MVI_4687.MOV", "MVI_4687", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_4687"),
            mk("2012/2012_02_12/movie/MVI_4687.mp4", "MVI_4687.mp4", "MVI_4687", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_4687"),

            mk("2012/2012_02_12/movie/MVI_5000.MOV", "MVI_5000.MOV", "MVI_5000", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_5000"),
            mk("2012/2012_02_12/movie/MVI_5000.mp4", "MVI_5000.mp4", "MVI_5000", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_5000"),
            mk("2012/2012_02_12/movie/MVI_5000.THM", "MVI_5000.THM", "MVI_5000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_5000"),

            mk("2012/2012_02_12/movie/MVI_6000.MOV", "MVI_6000.MOV", "MVI_6000", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_6000"),
            mk("2012/2012_02_12/movie/MVI_6000.AVI", "MVI_6000.AVI", "MVI_6000", ".avi", MediaKind::Video, "avi", FileRole::Original, "h_avi_6000"),
            mk("2012/2012_02_12/movie/MVI_6000.THM", "MVI_6000.THM", "MVI_6000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_6000"),

            mk("2012/2012_02_12/movie/MVI_7000.MOV", "MVI_7000.MOV", "MVI_7000", ".mov", MediaKind::Video, "mov", FileRole::Original, "h_mov_7000"),
            mk("2012/2012_02_12/movie/MVI_7000.mp4", "MVI_7000.mp4", "MVI_7000", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_7000"),
            mk("2012/2012_02_12/movie/MVI_7000.xmp", "MVI_7000.xmp", "MVI_7000", ".xmp", MediaKind::Other, "xmp", FileRole::Sidecar, "h_xmp_7000"),

            mk("2012/2012_02_12/movie/MVI_8000.mp4", "MVI_8000.mp4", "MVI_8000", ".mp4", MediaKind::Video, "mp4", FileRole::Original, "h_mp4_8000"),
            mk("2012/2012_02_12/movie/MVI_8000.THM", "MVI_8000.THM", "MVI_8000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_8000"),

            mk("2004/2004_05_01/CRW_9000.CRW", "CRW_9000.CRW", "CRW_9000", ".crw", MediaKind::Raw, "crw", FileRole::Original, "h_crw_9000"),
            mk("2004/2004_05_01/CRW_9000.JPG", "CRW_9000.JPG", "CRW_9000", ".jpg", MediaKind::Image, "jpeg", FileRole::Original, "h_jpg_9000"),
            mk("2004/2004_05_01/CRW_9000.THM", "CRW_9000.THM", "CRW_9000", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm_9000"),
        ];
        db.upsert_scanned_batch(&batch, run1).unwrap();

        let aid_of = |db: &Database, rel: &str| -> Option<i64> {
            db.conn
                .query_row(
                    "SELECT asset_id FROM files WHERE rel_path = ?1",
                    params![rel],
                    |r| r.get(0),
                )
                .unwrap()
        };

        // In-batch resolution already linked MVI_5000.THM -> MVI_5000.MOV, MVI_8000.THM -> MVI_8000.mp4, CRW_9000.THM -> CRW_9000.CRW
        assert_eq!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.MOV")
        );
        assert_ne!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_5000.mp4")
        );
        assert_eq!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_8000.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_8000.mp4")
        );
        assert_eq!(
            aid_of(&db, "2004/2004_05_01/CRW_9000.THM"),
            aid_of(&db, "2004/2004_05_01/CRW_9000.CRW")
        );
        // MVI_4687.THM was ingested before its parents -> still NULL until link_sidecar_files runs
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_4687.THM"), None);

        // Post-scan link_sidecar_files links MVI_4687.THM -> MVI_4687.MOV, while keeping MVI_6000.THM & MVI_7000.xmp NULL
        let rep = db.link_sidecar_files(&archive.id).unwrap();
        assert_eq!(rep.linked, 1);
        assert_eq!(rep.unmatched_or_ambiguous, 2);

        assert_eq!(
            aid_of(&db, "2012/2012_02_12/movie/MVI_4687.THM"),
            aid_of(&db, "2012/2012_02_12/movie/MVI_4687.MOV")
        );
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_6000.THM"), None);
        assert_eq!(aid_of(&db, "2012/2012_02_12/movie/MVI_7000.xmp"), None);
    }

    #[test]
    fn codex_pr41_thm_cross_copy_conflict_defers_and_reports_details() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_host("pc", "PC", "windows").unwrap();
        let make_st = |id: &str| StorageConfig {
            id: id.into(),
            root: PathBuf::from(format!(r"\\nas\{id}")),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some(id.into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        let nas_a = make_st("nas_a");
        let nas_b = make_st("nas_b");
        db.upsert_storage(&nas_a, "pc", StorageStatus::Online).unwrap();
        db.upsert_storage(&nas_b, "pc", StorageStatus::Online).unwrap();
        let run_a = db.start_scan_run(&nas_a.id, "full").unwrap();
        let run_b = db.start_scan_run(&nas_b.id, "full").unwrap();

        let mk = |sid: &str, name: &str, ext: &str, kind: MediaKind, fmt: &str, role: FileRole, hash: &str, ts: Option<&str>| UpsertFileInput {
            storage_id: sid.into(),
            rel_path: format!("2012/2012_02_12/movie/{name}"),
            file_name: name.into(),
            file_stem: "MVI_4687".into(),
            ext: ext.into(),
            byte_size: 4096,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: kind,
            format: fmt.into(),
            role,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: if kind == MediaKind::Video {
                Some(ExtractedMetadata {
                    extractor: "test".into(),
                    captured_at: ts.map(str::to_string),
                    duration_ms: Some(15_000),
                    ..Default::default()
                })
            } else {
                None
            },
        };

        // nas_a has MP4 registered first (no MOV) -> THM links to mp4_aid
        db.upsert_scanned_batch(
            &[
                mk("nas_a", "MVI_4687.mp4", ".mp4", MediaKind::Video, "mp4", FileRole::Backup, "h_mp4", None),
                mk("nas_a", "MVI_4687.THM", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm", None),
            ],
            run_a,
        )
        .unwrap();

        let mp4_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_a' AND ext = '.mp4'", [], |r| r.get(0)).unwrap();
        let thm_a_aid: Option<i64> = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_a' AND ext = '.thm'", [], |r| r.get(0)).unwrap();
        assert_eq!(thm_a_aid, Some(mp4_aid));

        // nas_b has MOV + MP4 + same-content THM -> THM candidate is mov_aid, which conflicts with nas_a's mp4_aid!
        db.upsert_scanned_batch(
            &[
                mk("nas_b", "MVI_4687.MOV", ".mov", MediaKind::Video, "mov", FileRole::Backup, "h_mov", Some("2012-02-12T18:44:34")),
                mk("nas_b", "MVI_4687.mp4", ".mp4", MediaKind::Video, "mp4", FileRole::Backup, "h_mp4", None),
                mk("nas_b", "MVI_4687.THM", ".thm", MediaKind::Other, "thm", FileRole::Sidecar, "h_thm", None),
            ],
            run_b,
        )
        .unwrap();

        let mov_aid: i64 = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_b' AND ext = '.mov'", [], |r| r.get(0)).unwrap();
        let (thm_b_fid, thm_b_aid, thm_cid): (i64, Option<i64>, i64) = db.conn.query_row(
            "SELECT id, asset_id, content_id FROM files WHERE storage_id = 'nas_b' AND ext = '.thm'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        // In-batch lookup deferred rather than splitting THM content across two Assets
        assert_eq!(thm_b_aid, None);

        // link_sidecar_files also defers and reports the exact conflict
        let rep = db.link_sidecar_files("nas_b").unwrap();
        assert_eq!(rep.linked, 0);
        assert_eq!(rep.conflicts.len(), 1);
        assert_eq!(rep.conflicts[0].file_id, thm_b_fid);
        assert_eq!(rep.conflicts[0].candidate_asset_id, mov_aid);
        assert_eq!(rep.conflicts[0].existing_asset_ids, vec![mp4_aid]);

        let distinct_thm_assets: i64 = db.conn.query_row(
            "SELECT COUNT(DISTINCT asset_id) FROM files WHERE content_id = ?1 AND asset_id IS NOT NULL",
            params![thm_cid],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(distinct_thm_assets, 1);

        // Once video derivative linking merges mp4_aid -> mov_aid, both THM copies unify cleanly on mov_aid
        let link_rep = db.link_derivative_jpegs(&DerivativeLinkOptions::default()).unwrap();
        assert_eq!(link_rep.linked_assets, 1);
        let thm_a_after: Option<i64> = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_a' AND ext = '.thm'", [], |r| r.get(0)).unwrap();
        let thm_b_after: Option<i64> = db.conn.query_row("SELECT asset_id FROM files WHERE storage_id = 'nas_b' AND ext = '.thm'", [], |r| r.get(0)).unwrap();
        assert_eq!(thm_a_after, Some(mov_aid));
        assert_eq!(thm_b_after, Some(mov_aid));
    }
}
