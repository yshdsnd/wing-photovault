use super::*;

impl Database {
    /// Read the persistent `catalog_id` (UUID v7) from `catalog_meta` if present.
    /// Safe on read-only connections.
    pub fn catalog_id(&self) -> DbResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Return the catalog's persistent `catalog_id`, generating and persisting a UUID v7
    /// into `catalog_meta` if this v11 catalog predates `catalog_id`.
    pub fn ensure_catalog_id(&self) -> DbResult<String> {
        if let Some(existing) = self.catalog_id()? {
            if !existing.trim().is_empty() {
                return Ok(existing);
            }
        }
        let generated = Uuid::now_v7().to_string();
        self.conn.execute(
            "INSERT OR IGNORE INTO catalog_meta (key, value, updated_at)
             VALUES ('catalog_id', ?1, datetime('now'))",
            params![generated],
        )?;
        self.catalog_id()?
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| DbError::InvalidInput("failed to persist catalog_id".into()))
    }

    pub fn backup_to_snapshot(&self, dst_path: &Path) -> DbResult<u64> {
        if let Some(parent) = dst_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let file_name = dst_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                DbError::InvalidInput("backup destination must include a file name".into())
            })?;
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

        if tmp_path.try_exists()? {
            return Err(DbError::InvalidInput(
                "temporary snapshot already exists".into(),
            ));
        }

        let tmp_str = tmp_path.to_str().ok_or_else(|| {
            DbError::InvalidInput("non-UTF-8 snapshot path is not supported".into())
        })?;

        if let Err(err) = self.conn.execute("VACUUM INTO ?1", params![tmp_str]) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }

        // Verify the snapshot before publishing it to dst_path (Fail Closed).
        let verify_res = (|| -> DbResult<()> {
            let snap_db = Database::open_snapshot_read_only(&tmp_path)?;
            let mut issues = snap_db.integrity_check()?;
            issues.extend(snap_db.foreign_key_check()?);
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
        let published = fs::hard_link(&tmp_path, dst_path);
        fs::remove_file(&tmp_path)?;
        published?;
        Ok(byte_size)
    }

    pub fn get_file_role_and_presence(
        &self,
        storage_id: &str,
        rel_path: &str,
    ) -> DbResult<Option<(String, String)>> {
        self.conn
            .query_row(
                "SELECT role, presence FROM files WHERE (SELECT id FROM storage_config WHERE storage_key=files.storage_key) = ?1 AND rel_path = ?2",
                params![storage_id, rel_path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn has_verified_file_at(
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
                     WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?1
                       AND f.rel_path = ?2
                       AND f.presence = 'present' AND f.last_verified_at IS NOT NULL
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
                     WHERE (SELECT id FROM storage_config WHERE storage_key=files.storage_key) = ?1
                       AND rel_path = ?2
                       AND presence = 'present' AND last_verified_at IS NOT NULL
                     LIMIT 1",
                    params![storage_id, rel_path],
                    |r| r.get(0),
                )
                .optional()?
        };
        Ok(found.is_some())
    }

    pub fn mark_file_presence(&self, file_id: i64, presence: Presence) -> DbResult<()> {
        let now = now_utc_ns()?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE files SET presence = ?1, updated_at = ?2 WHERE id = ?3",
            params![presence.as_str(), now, file_id],
        )?;
        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn find_healthy_copies_elsewhere(
        &self,
        content_id: i64,
        exclude_file_id: i64,
    ) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT (SELECT id FROM storage_config WHERE storage_key=files.storage_key), rel_path
             FROM files
             WHERE content_id = ?1
               AND id != ?2
               AND presence = 'present' AND last_verified_at IS NOT NULL
             ORDER BY (SELECT id FROM storage_config WHERE storage_key=files.storage_key) ASC, rel_path ASC",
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
                    last_seen_at: r.get::<_, Option<i64>>(5)?.map(format_utc_ns),
                    last_verified_at: r.get::<_, Option<i64>>(6)?.map(format_utc_ns),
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
                    "SELECT f.content_id, f.id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.role, f.presence
                     FROM files f
                     WHERE f.content_id IN ({placeholders})
                       AND f.presence = 'present'
                     ORDER BY (SELECT id FROM storage_config WHERE storage_key=f.storage_key) ASC, f.rel_path ASC"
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

    // A size/mtime match alone is not evidence for discarding another copy.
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
                 WHERE presence = 'present' AND last_verified_at IS NOT NULL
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

    pub fn count_present_copies_for_content(
        &self,
        content_id: i64,
        exclude_file_id: Option<i64>,
    ) -> DbResult<u64> {
        let count: i64 = match exclude_file_id {
            Some(fid) => self.conn.query_row(
                "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND presence = 'present' AND last_verified_at IS NOT NULL AND id != ?2",
                params![content_id, fid],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM files WHERE content_id = ?1 AND presence = 'present' AND last_verified_at IS NOT NULL",
                params![content_id],
                |r| r.get(0),
            )?,
        };
        Ok(count.max(0) as u64)
    }

    pub fn stream_storage_manifest<F>(&self, storage_id: &str, mut on_record: F) -> DbResult<u64>
    where
        F: FnMut(ScanManifestRecord) -> std::io::Result<()>,
    {
        let mut stmt = self.conn.prepare(
            "SELECT (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path, f.file_name, f.file_stem, f.ext,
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
             WHERE (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?1 AND f.presence = 'present'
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
            .map(
                |(key, (assets_affected, contents_affected))| LensAliasChange {
                    raw_lens: key.raw,
                    previous_lens: key.previous,
                    normalized_lens: key.normalized,
                    assets_affected,
                    contents_affected,
                },
            )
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
            let now = now_utc_ns()?;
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
                bump_catalog_generation(&tx)?;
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

    pub fn seed_synthetic_benchmark(
        &mut self,
        target_files: usize,
    ) -> DbResult<SeedBenchmarkReport> {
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
            io_group: None,
            exclude_paths: vec![],
            remote_scan: None,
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
            io_group: None,
            exclude_paths: vec![],
            remote_scan: None,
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

        let now = now_utc_ns()?;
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
                        storage_key, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, content_id, asset_id, role,
                        presence, last_seen_scan_id, last_seen_at, last_verified_at,
                        created_at, updated_at
                     ) VALUES ((SELECT storage_key FROM storage_config WHERE id=?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'present', ?11, ?12, ?12, ?12, ?12)",
                )?;

                for i in asset_idx..chunk_end {
                    let year = 2003 + (i % 24);
                    let month = 1 + ((i / 24) % 12);
                    let day = 1 + ((i / 288) % 28);
                    let sec_of_day = (i * 17) % 86_400;
                    let hour = sec_of_day / 3600;
                    let minute = (sec_of_day % 3600) / 60;
                    let second = sec_of_day % 60;
                    let captured_at =
                        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
                    let cam = CAMERAS[i % CAMERAS.len()];
                    let lens = LENSES[(i / 3) % LENSES.len()];
                    let focal = 100.0 + ((i % 7) as f64) * 100.0;
                    let iso = 100i64 * (1 << (i % 6));
                    let public_id = Uuid::now_v7().to_string();

                    ins_asset.execute(params![
                        public_id,
                        captured_at,
                        cam,
                        lens,
                        focal,
                        iso,
                        now
                    ])?;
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
                        tx.execute(
                            "INSERT INTO asset_contents VALUES(?1,?2)",
                            params![asset_id, content_id],
                        )?;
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
                        let rel_path =
                            format!("{year:04}/{year:04}_{month:02}_{day:02}/{file_name}");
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
                        tx.execute(
                            "INSERT INTO asset_contents VALUES(?1,?2)",
                            params![asset_id, content_id],
                        )?;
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
                        let rel_path =
                            format!("{year:04}/{year:04}_{month:02}_{day:02}/{file_name}");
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
            bump_catalog_generation(&tx)?;
            tx.commit()?;
            asset_idx = chunk_end;
        }

        Ok(SeedBenchmarkReport {
            files_created,
            assets_created,
            contents_created,
        })
    }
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
                   AND f.presence = 'present' AND f.last_verified_at IS NOT NULL
                   AND f.content_id = c.id
                   AND (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?1
                 LIMIT 1",
                params![storage_id, hash_hex],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }
}

impl Database {
    pub fn bump_catalog_generation(&self) -> DbResult<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let g = bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(g)
    }
}
