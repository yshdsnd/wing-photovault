use super::*;

impl Database {
    pub fn stats_by_year(&self) -> DbResult<Vec<YearStatsRow>> {
        self.stats_by_year_with_options(false)
    }

    pub fn stats_by_year_with_options(&self, split_extenders: bool) -> DbResult<Vec<YearStatsRow>> {
        self.stats_by_year_filtered(&StatsFilter {
            split_extenders,
            ..Default::default()
        })
    }

    pub fn stats_by_year_filtered(&self, filter: &StatsFilter) -> DbResult<Vec<YearStatsRow>> {
        const YEAR_EXPR: &str =
            "CASE WHEN a.captured_at IS NOT NULL AND length(a.captured_at) >= 10 \
             AND substr(a.captured_at, 1, 4) >= '1970' AND substr(a.captured_at, 1, 4) <= '2999' \
             THEN substr(a.captured_at, 1, 4) ELSE '(unknown)' END";
        const DAY_EXPR: &str =
            "CASE WHEN a.captured_at IS NOT NULL AND length(a.captured_at) >= 10 \
             AND substr(a.captured_at, 1, 4) >= '1970' AND substr(a.captured_at, 1, 4) <= '2999' \
             THEN substr(a.captured_at, 1, 10) ELSE NULL END";

        let mut asset_where = String::from("WHERE 1=1");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        let mut base_rows: Vec<(String, i64, i64)> = Vec::new();
        {
            let sql = format!(
                "SELECT {YEAR_EXPR} AS yr, COUNT(*), COUNT(DISTINCT {DAY_EXPR})
                 FROM assets a
                 {asset_where}
                 GROUP BY yr
                 ORDER BY CASE WHEN yr = '(unknown)' THEN 1 ELSE 0 END, yr ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            for row in rows {
                base_rows.push(row?);
            }
        }

        let mut top_cam_by_year: HashMap<String, (String, i64)> = HashMap::new();
        {
            let sql = format!(
                "SELECT {YEAR_EXPR} AS yr, a.camera_model, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.camera_model IS NOT NULL
                 GROUP BY yr, a.camera_model"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (yr, cam, cnt) = row?;
                let replace = match top_cam_by_year.get(&yr) {
                    None => true,
                    Some((prev_name, prev_cnt)) => {
                        cnt > *prev_cnt || (cnt == *prev_cnt && cam < *prev_name)
                    }
                };
                if replace {
                    top_cam_by_year.insert(yr, (cam, cnt));
                }
            }
        }

        let mut top_lens_by_year: HashMap<String, (String, i64)> = HashMap::new();
        {
            let sql = format!(
                "SELECT {YEAR_EXPR} AS yr, a.lens_model, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.lens_model IS NOT NULL
                 GROUP BY yr, a.lens_model"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            if !filter.split_extenders {
                for row in rows {
                    let (yr, lens, cnt) = row?;
                    let replace = match top_lens_by_year.get(&yr) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if replace {
                        top_lens_by_year.insert(yr, (lens, cnt));
                    }
                }
            } else {
                let mut counts: HashMap<(String, String), i64> = HashMap::new();
                for row in rows {
                    let (yr, lens, cnt) = row?;
                    let (parent, _) = split_lens_extender(&lens);
                    *counts.entry((yr, parent)).or_insert(0) += cnt;
                }
                for ((yr, lens), cnt) in counts {
                    let replace = match top_lens_by_year.get(&yr) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if replace {
                        top_lens_by_year.insert(yr, (lens, cnt));
                    }
                }
            }
        }

        Ok(base_rows
            .into_iter()
            .map(|(year, assets, active_days)| {
                let top_camera = top_cam_by_year.remove(&year).map(|(name, _)| name);
                let top_lens = top_lens_by_year.remove(&year).map(|(name, _)| name);
                YearStatsRow {
                    year,
                    assets,
                    active_days,
                    top_camera,
                    top_lens,
                }
            })
            .collect())
    }

    pub fn gear_history(&self) -> DbResult<GearHistoryReport> {
        self.gear_history_with_options(false)
    }

    pub fn gear_history_with_options(&self, split_extenders: bool) -> DbResult<GearHistoryReport> {
        self.gear_history_filtered(&StatsFilter {
            split_extenders,
            ..Default::default()
        })
    }

    pub fn gear_history_filtered(&self, filter: &StatsFilter) -> DbResult<GearHistoryReport> {
        const VALID_DAY: &str =
            "CASE WHEN a.captured_at IS NOT NULL AND length(a.captured_at) >= 10 \
             AND substr(a.captured_at, 1, 4) >= '1970' AND substr(a.captured_at, 1, 4) <= '2999' \
             THEN substr(a.captured_at, 1, 10) ELSE NULL END";

        let mut asset_where = String::from("WHERE 1=1");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        // Compute top partner lens per camera and top partner camera per lens in one pass.
        let mut top_lens_for_cam: HashMap<String, (String, i64)> = HashMap::new();
        let mut top_cam_for_lens: HashMap<String, (String, i64)> = HashMap::new();
        {
            let sql = format!(
                "SELECT a.camera_model, a.lens_model, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.camera_model IS NOT NULL AND a.lens_model IS NOT NULL
                 GROUP BY a.camera_model, a.lens_model"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            if !filter.split_extenders {
                for row in rows {
                    let (cam, lens, cnt) = row?;
                    let update_cam = match top_lens_for_cam.get(&cam) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if update_cam {
                        top_lens_for_cam.insert(cam.clone(), (lens.clone(), cnt));
                    }
                    let update_lens = match top_cam_for_lens.get(&lens) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && cam < *prev_name)
                        }
                    };
                    if update_lens {
                        top_cam_for_lens.insert(lens, (cam, cnt));
                    }
                }
            } else {
                let mut cam_parent_counts: HashMap<(String, String), i64> = HashMap::new();
                let mut lens_cam_counts: HashMap<(String, String), i64> = HashMap::new();
                for row in rows {
                    let (cam, lens, cnt) = row?;
                    let (parent, ext) = split_lens_extender(&lens);
                    *cam_parent_counts
                        .entry((cam.clone(), parent.clone()))
                        .or_insert(0) += cnt;
                    *lens_cam_counts.entry((parent, cam.clone())).or_insert(0) += cnt;
                    if let Some(ext_name) = ext {
                        *lens_cam_counts.entry((ext_name, cam)).or_insert(0) += cnt;
                    }
                }
                for ((cam, lens), cnt) in cam_parent_counts {
                    let update_cam = match top_lens_for_cam.get(&cam) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && lens < *prev_name)
                        }
                    };
                    if update_cam {
                        top_lens_for_cam.insert(cam, (lens, cnt));
                    }
                }
                for ((lens, cam), cnt) in lens_cam_counts {
                    let update_lens = match top_cam_for_lens.get(&lens) {
                        None => true,
                        Some((prev_name, prev_cnt)) => {
                            cnt > *prev_cnt || (cnt == *prev_cnt && cam < *prev_name)
                        }
                    };
                    if update_lens {
                        top_cam_for_lens.insert(lens, (cam, cnt));
                    }
                }
            }
        }

        let mut cameras = Vec::new();
        {
            let sql = format!(
                "SELECT a.camera_model, COUNT(*), COUNT(DISTINCT {VALID_DAY}),
                        MIN({VALID_DAY}), MAX({VALID_DAY})
                 FROM assets a
                 {asset_where} AND a.camera_model IS NOT NULL
                 GROUP BY a.camera_model
                 ORDER BY CASE WHEN MIN({VALID_DAY}) IS NULL THEN 1 ELSE 0 END,
                          MIN({VALID_DAY}) ASC, COUNT(*) DESC, a.camera_model ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds.clone()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (name, assets, active_days, first_captured, last_captured) = row?;
                let top_partner = top_lens_for_cam.remove(&name).map(|(p, _)| p);
                cameras.push(GearTimelineRow {
                    name,
                    assets,
                    active_days,
                    first_captured,
                    last_captured,
                    top_partner,
                });
            }
        }

        let mut lenses = Vec::new();
        if !filter.split_extenders {
            let sql = format!(
                "SELECT a.lens_model, COUNT(*), COUNT(DISTINCT {VALID_DAY}),
                        MIN({VALID_DAY}), MAX({VALID_DAY})
                 FROM assets a
                 {asset_where} AND a.lens_model IS NOT NULL
                 GROUP BY a.lens_model
                 ORDER BY CASE WHEN MIN({VALID_DAY}) IS NULL THEN 1 ELSE 0 END,
                          MIN({VALID_DAY}) ASC, COUNT(*) DESC, a.lens_model ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (name, assets, active_days, first_captured, last_captured) = row?;
                let top_partner = top_cam_for_lens.remove(&name).map(|(p, _)| p);
                lenses.push(GearTimelineRow {
                    name,
                    assets,
                    active_days,
                    first_captured,
                    last_captured,
                    top_partner,
                });
            }
        } else {
            #[derive(Default)]
            struct SplitLensAgg {
                assets: i64,
                days: HashSet<String>,
                first: Option<String>,
                last: Option<String>,
            }
            impl SplitLensAgg {
                fn add(&mut self, day: Option<&str>, cnt: i64) {
                    self.assets += cnt;
                    if let Some(d) = day {
                        self.days.insert(d.to_string());
                        if self.first.as_deref().is_none_or(|f| d < f) {
                            self.first = Some(d.to_string());
                        }
                        if self.last.as_deref().is_none_or(|l| d > l) {
                            self.last = Some(d.to_string());
                        }
                    }
                }
            }

            let sql = format!(
                "SELECT a.lens_model, {VALID_DAY} AS d, COUNT(*)
                 FROM assets a
                 {asset_where} AND a.lens_model IS NOT NULL
                 GROUP BY a.lens_model, d"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            let mut aggs: HashMap<String, SplitLensAgg> = HashMap::new();
            for row in rows {
                let (lens_raw, day_opt, cnt) = row?;
                let (parent, ext) = split_lens_extender(&lens_raw);
                aggs.entry(parent).or_default().add(day_opt.as_deref(), cnt);
                if let Some(ext_name) = ext {
                    aggs.entry(ext_name)
                        .or_default()
                        .add(day_opt.as_deref(), cnt);
                }
            }

            for (name, agg) in aggs {
                let top_partner = top_cam_for_lens.remove(&name).map(|(p, _)| p);
                lenses.push(GearTimelineRow {
                    name,
                    assets: agg.assets,
                    active_days: agg.days.len() as i64,
                    first_captured: agg.first,
                    last_captured: agg.last,
                    top_partner,
                });
            }
            lenses.sort_by(|a, b| {
                a.first_captured
                    .is_none()
                    .cmp(&b.first_captured.is_none())
                    .then_with(|| a.first_captured.cmp(&b.first_captured))
                    .then_with(|| b.assets.cmp(&a.assets))
                    .then_with(|| a.name.cmp(&b.name))
            });
        }

        Ok(GearHistoryReport { cameras, lenses })
    }

    pub fn focal_distribution(&self, filter: &StatsFilter) -> DbResult<FocalDistributionReport> {
        self.focal_distribution_with_crops(filter, &HashMap::new())
    }

    pub fn focal_distribution_with_crops(
        &self,
        filter: &StatsFilter,
        custom_crop_factors: &HashMap<String, f64>,
    ) -> DbResult<FocalDistributionReport> {
        const BUCKET_DEFS: [(&str, i64, i64); 12] = [
            ("< 24mm", 0, 23),
            ("24-35mm", 24, 35),
            ("36-70mm", 36, 70),
            ("71-135mm", 71, 135),
            ("136-200mm", 136, 200),
            ("201-300mm", 201, 300),
            ("301-400mm", 301, 400),
            ("401-500mm", 401, 500),
            ("501-600mm", 501, 600),
            ("601-800mm", 601, 800),
            ("801-1200mm", 801, 1200),
            ("> 1200mm", 1201, i64::MAX),
        ];

        let mut asset_where =
            String::from("WHERE a.focal_length_mm IS NOT NULL AND a.focal_length_mm > 0");
        let mut asset_binds: Vec<rusqlite::types::Value> = Vec::new();
        append_stats_asset_where("a", filter, &mut asset_where, &mut asset_binds);

        let mut total_with_focal = 0i64;
        let mut actual_sum = 0.0f64;
        let mut actual_min: Option<f64> = None;
        let mut actual_max: Option<f64> = None;
        let mut actual_buckets = [0i64; 12];
        let mut actual_exact_map: HashMap<i64, i64> = HashMap::new();

        let mut eq_resolved = 0i64;
        let mut eq_non_ff = 0i64;
        let mut eq_exif = 0i64;
        let mut eq_crop = 0i64;
        let mut eq_unresolved = 0i64;
        let mut eq_sum = 0.0f64;
        let mut eq_min: Option<f64> = None;
        let mut eq_max: Option<f64> = None;
        let mut eq_buckets = [0i64; 12];
        let mut eq_exact_map: HashMap<i64, i64> = HashMap::new();
        let mut unresolved_cams: HashSet<String> = HashSet::new();
        // (camera_name, source) -> (weighted_crop_sum, count)
        let mut non_ff_crops: HashMap<(String, &'static str), (f64, i64)> = HashMap::new();

        {
            let sql = format!(
                "SELECT a.camera_model, a.focal_length_mm, a.focal_length_35mm, COUNT(*)
                 FROM assets a
                 {asset_where}
                 GROUP BY a.camera_model, a.focal_length_mm, a.focal_length_35mm"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(asset_binds), |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, Option<f64>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (cam_opt, focal_mm, exif_35_opt, cnt) = row?;
                if !focal_mm.is_finite() || focal_mm <= 0.0 || cnt <= 0 {
                    continue;
                }

                // Actual focal length accumulation
                total_with_focal += cnt;
                actual_sum += focal_mm * (cnt as f64);
                actual_min = Some(actual_min.map_or(focal_mm, |m| m.min(focal_mm)));
                actual_max = Some(actual_max.map_or(focal_mm, |m| m.max(focal_mm)));
                let mm_round = focal_mm.round() as i64;
                for (idx, &(_, lo, hi)) in BUCKET_DEFS.iter().enumerate() {
                    if mm_round >= lo && mm_round <= hi {
                        actual_buckets[idx] += cnt;
                        break;
                    }
                }
                *actual_exact_map.entry(mm_round).or_insert(0) += cnt;

                // 35mm-equivalent resolution
                match resolve_focal_length_35mm(
                    focal_mm,
                    exif_35_opt,
                    cam_opt.as_deref(),
                    custom_crop_factors,
                ) {
                    Some(res) => {
                        eq_resolved += cnt;
                        eq_sum += res.focal_35mm * (cnt as f64);
                        eq_min = Some(eq_min.map_or(res.focal_35mm, |m| m.min(res.focal_35mm)));
                        eq_max = Some(eq_max.map_or(res.focal_35mm, |m| m.max(res.focal_35mm)));
                        let mm35_round = res.focal_35mm.round() as i64;
                        for (idx, &(_, lo, hi)) in BUCKET_DEFS.iter().enumerate() {
                            if mm35_round >= lo && mm35_round <= hi {
                                eq_buckets[idx] += cnt;
                                break;
                            }
                        }
                        *eq_exact_map.entry(mm35_round).or_insert(0) += cnt;

                        match res.source {
                            Focal35Source::Exif35mm => eq_exif += cnt,
                            Focal35Source::ConfigCrop | Focal35Source::BuiltinCrop => {
                                eq_crop += cnt
                            }
                        }

                        if !is_full_frame_crop(res.crop_factor) {
                            eq_non_ff += cnt;
                            let cam_label = cam_opt
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("unknown")
                                .to_string();
                            let entry = non_ff_crops
                                .entry((cam_label, res.source.as_str()))
                                .or_insert((0.0, 0));
                            entry.0 += res.crop_factor * (cnt as f64);
                            entry.1 += cnt;
                        }
                    }
                    None => {
                        eq_unresolved += cnt;
                        if let Some(c) = cam_opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        {
                            unresolved_cams.insert(c.to_string());
                        } else {
                            unresolved_cams.insert("(no camera model)".to_string());
                        }
                    }
                }
            }
        }

        let to_top_exact = |map: HashMap<i64, i64>| -> Vec<FocalExactRow> {
            let mut v: Vec<FocalExactRow> = map
                .into_iter()
                .map(|(focal_mm, count)| FocalExactRow { focal_mm, count })
                .collect();
            v.sort_by(|a, b| {
                b.count
                    .cmp(&a.count)
                    .then_with(|| a.focal_mm.cmp(&b.focal_mm))
            });
            v.truncate(12);
            v
        };
        let to_buckets = |counts: [i64; 12]| -> Vec<FocalBucketRow> {
            BUCKET_DEFS
                .iter()
                .enumerate()
                .map(|(idx, &(label, _, _))| FocalBucketRow {
                    label: label.to_string(),
                    count: counts[idx],
                })
                .collect()
        };

        let avg_mm = if total_with_focal > 0 {
            Some(actual_sum / (total_with_focal as f64))
        } else {
            None
        };

        let equiv_35mm = if eq_resolved > 0 || eq_unresolved > 0 {
            let mut applied_crop_factors: Vec<CameraCropSummary> = non_ff_crops
                .into_iter()
                .map(
                    |((camera, source), (weighted_sum, count))| CameraCropSummary {
                        camera,
                        crop_factor: ((weighted_sum / (count as f64)) * 100.0).round() / 100.0,
                        source: source.to_string(),
                        count,
                    },
                )
                .collect();
            applied_crop_factors
                .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.camera.cmp(&b.camera)));

            let mut unresolved_cameras: Vec<String> = unresolved_cams.into_iter().collect();
            unresolved_cameras.sort();
            unresolved_cameras.truncate(10);

            Some(Focal35DistributionReport {
                resolved_count: eq_resolved,
                converted_non_ff_count: eq_non_ff,
                exif_35mm_count: eq_exif,
                crop_calculated_count: eq_crop,
                unresolved_count: eq_unresolved,
                unresolved_cameras,
                applied_crop_factors,
                min_mm: eq_min,
                max_mm: eq_max,
                avg_mm: if eq_resolved > 0 {
                    Some(eq_sum / (eq_resolved as f64))
                } else {
                    None
                },
                buckets: to_buckets(eq_buckets),
                top_exact_mm: to_top_exact(eq_exact_map),
            })
        } else {
            None
        };

        Ok(FocalDistributionReport {
            total_with_focal,
            min_mm: actual_min,
            max_mm: actual_max,
            avg_mm,
            buckets: to_buckets(actual_buckets),
            top_exact_mm: to_top_exact(actual_exact_map),
            equiv_35mm,
        })
    }

    pub fn find_duplicates(&self, filter: &DuplicateFilter) -> DbResult<DuplicateReport> {
        let compiled_path_regex = filter
            .path_regex
            .as_deref()
            .map(compile_path_regex)
            .transpose()?;
        let mut sql = String::from(
            "SELECT f.content_id, c.hash_algo, c.hash_hex, c.format, c.byte_size,
                    f.id, f.asset_id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path,
                    s.tier, s.access_mode, s.backup_mode, f.role, s.priority
             FROM files f
             JOIN contents c ON c.id = f.content_id
             JOIN storage_config s ON s.storage_key = f.storage_key
             WHERE f.presence = 'present'
               AND f.content_id IS NOT NULL
               AND f.content_id IN (
                   SELECT f2.content_id
                   FROM files f2
                   WHERE f2.presence = 'present'
                     AND f2.content_id IS NOT NULL",
        );

        // Keep the subquery strictly covered by `idx_files_presence_content_storage (presence, content_id, storage_id)`
        // so SQLite performs a linear covering-index scan without random table lookups or a temp B-tree.
        // Sidecar exclusion (`f.role != 'sidecar'`) is applied on the outer query and `raw_files.len() < 2`
        // discards any group that drops below 2 files after filtering.
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(sid) = &filter.storage_id {
            sql.push_str(
                " AND (SELECT id FROM storage_config WHERE storage_key=f2.storage_key) = ?",
            );
            bind_values.push(sid.clone().into());
        }
        sql.push_str(" GROUP BY f2.content_id HAVING COUNT(*) > 1)");

        if !filter.include_sidecars {
            sql.push_str(" AND f.role != 'sidecar'");
        }
        if let Some(sid) = &filter.storage_id {
            sql.push_str(
                " AND (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?",
            );
            bind_values.push(sid.clone().into());
        }
        if filter.min_bytes > 0 {
            sql.push_str(" AND c.byte_size >= ?");
            bind_values.push((filter.min_bytes.min(i64::MAX as u64) as i64).into());
        }
        sql.push_str(" ORDER BY f.content_id ASC, (SELECT id FROM storage_config WHERE storage_key=f.storage_key) ASC, f.rel_path ASC, f.id ASC");

        #[derive(Clone)]
        struct RawRow {
            content_id: i64,
            hash_algo: String,
            hash_hex: String,
            format: String,
            byte_size: i64,
            file_id: i64,
            asset_id: Option<i64>,
            storage_id: String,
            rel_path: String,
            tier: String,
            access_mode: String,
            backup_mode: String,
            role: String,
            priority: i32,
        }

        let mut grouped: BTreeMap<i64, Vec<RawRow>> = BTreeMap::new();
        {
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
                Ok(RawRow {
                    content_id: r.get(0)?,
                    hash_algo: r.get(1)?,
                    hash_hex: r.get(2)?,
                    format: r.get(3)?,
                    byte_size: r.get(4)?,
                    file_id: r.get(5)?,
                    asset_id: r.get(6)?,
                    storage_id: r.get(7)?,
                    rel_path: r.get(8)?,
                    tier: r.get(9)?,
                    access_mode: r.get(10)?,
                    backup_mode: r.get(11)?,
                    role: r.get(12)?,
                    priority: r.get(13)?,
                })
            })?;
            for row in rows {
                let r = row?;
                grouped.entry(r.content_id).or_default().push(r);
            }
        }

        let include_protected_dups = filter.include_backups || filter.storage_id.is_some();
        let mut groups: Vec<DuplicateGroup> = Vec::new();

        for (content_id, raw_files) in grouped {
            if raw_files.len() < 2 {
                continue;
            }
            let mut managed_rows: Vec<&RawRow> = Vec::new();
            let mut protected_by_storage: HashMap<&str, Vec<&RawRow>> = HashMap::new();

            for rf in &raw_files {
                let is_protected = rf.access_mode == "read_only"
                    || rf.tier == "backup"
                    || rf.backup_mode == "external";
                if is_protected {
                    protected_by_storage
                        .entry(rf.storage_id.as_str())
                        .or_default()
                        .push(rf);
                } else {
                    managed_rows.push(rf);
                }
            }

            let has_actionable = managed_rows.len() >= 2;
            let has_protected_internal_dup = protected_by_storage.values().any(|v| v.len() >= 2);

            // Intentional cross-tier backups (e.g. 1 managed + 1 backup, or 1 per distinct backup)
            // are NEVER duplicates.
            if !has_actionable && !(include_protected_dups && has_protected_internal_dup) {
                continue;
            }

            // Deterministic advisory keeper selection among managed copies:
            // highest storage priority first (e.g. Hot NVMe > Warm SATA SSD > Archive HDD),
            // then earliest cataloged file_id (preserves original over later ad-hoc copies),
            // then shortest rel_path, then lexicographical rel_path.
            managed_rows.sort_by(|a, b| {
                b.priority
                    .cmp(&a.priority)
                    .then_with(|| a.file_id.cmp(&b.file_id))
                    .then_with(|| a.rel_path.len().cmp(&b.rel_path.len()))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });

            let mut files: Vec<DuplicateFileRow> = Vec::new();
            let mut actionable_redundant: usize = 0;
            let mut protected_redundant: usize = 0;

            if has_actionable {
                for (idx, rf) in managed_rows.iter().enumerate() {
                    let rec = if idx == 0 { "keep" } else { "duplicate" };
                    if idx > 0 {
                        actionable_redundant += 1;
                    }
                    files.push(DuplicateFileRow {
                        file_id: rf.file_id,
                        asset_id: rf.asset_id,
                        storage_id: rf.storage_id.clone(),
                        rel_path: rf.rel_path.clone(),
                        tier: rf.tier.clone(),
                        access_mode: rf.access_mode.clone(),
                        backup_mode: rf.backup_mode.clone(),
                        role: rf.role.clone(),
                        protected: false,
                        recommendation: rec.to_string(),
                    });
                }
            }

            if include_protected_dups && has_protected_internal_dup {
                let mut sids: Vec<&str> = protected_by_storage.keys().copied().collect();
                sids.sort_unstable();
                for sid in sids {
                    let list = &protected_by_storage[sid];
                    if list.len() < 2 {
                        continue;
                    }
                    protected_redundant += list.len() - 1;
                    for rf in list {
                        files.push(DuplicateFileRow {
                            file_id: rf.file_id,
                            asset_id: rf.asset_id,
                            storage_id: rf.storage_id.clone(),
                            rel_path: rf.rel_path.clone(),
                            tier: rf.tier.clone(),
                            access_mode: rf.access_mode.clone(),
                            backup_mode: rf.backup_mode.clone(),
                            role: rf.role.clone(),
                            protected: true,
                            recommendation: "protected".to_string(),
                        });
                    }
                }
            }

            if filter.path_prefix.is_some()
                || filter.path_contains.is_some()
                || compiled_path_regex.is_some()
            {
                let any_match = files.iter().any(|f| {
                    matches_rel_path_filter_with_regex(
                        &f.rel_path,
                        filter.path_prefix.as_deref(),
                        filter.path_contains.as_deref(),
                        compiled_path_regex.as_ref(),
                    )
                });
                if !any_match {
                    continue;
                }
            }

            let meta = &raw_files[0];
            let total_copies = files.len();
            let actionable_copies = if has_actionable {
                managed_rows.len()
            } else {
                0
            };
            let protected_copies = total_copies.saturating_sub(actionable_copies);
            let reclaimable_bytes = meta.byte_size.saturating_mul(actionable_redundant as i64);
            let redundant_bytes = meta
                .byte_size
                .saturating_mul((actionable_redundant + protected_redundant) as i64);

            groups.push(DuplicateGroup {
                content_id,
                hash_algo: meta.hash_algo.clone(),
                hash_hex: meta.hash_hex.clone(),
                format: meta.format.clone(),
                byte_size: meta.byte_size,
                total_copies,
                actionable_copies,
                protected_copies,
                reclaimable_bytes,
                redundant_bytes,
                files,
            });
        }

        groups.sort_by(|a, b| {
            b.reclaimable_bytes
                .cmp(&a.reclaimable_bytes)
                .then_with(|| b.redundant_bytes.cmp(&a.redundant_bytes))
                .then_with(|| b.byte_size.cmp(&a.byte_size))
                .then_with(|| a.content_id.cmp(&b.content_id))
        });

        let total_groups = groups.len();
        let actionable_groups = groups.iter().filter(|g| g.actionable_copies >= 2).count();
        let protected_only_groups = total_groups.saturating_sub(actionable_groups);
        let actionable_redundant_files: usize = groups
            .iter()
            .map(|g| g.actionable_copies.saturating_sub(1))
            .sum();
        let total_redundant_files: usize = groups
            .iter()
            .map(|g| {
                let mut r = g.actionable_copies.saturating_sub(1);
                if g.protected_copies >= 2 {
                    let mut by_s: HashMap<&str, usize> = HashMap::new();
                    for f in &g.files {
                        if f.protected {
                            *by_s.entry(f.storage_id.as_str()).or_insert(0) += 1;
                        }
                    }
                    r += by_s.values().map(|c| c.saturating_sub(1)).sum::<usize>();
                }
                r
            })
            .sum();
        let reclaimable_bytes: i64 = groups.iter().map(|g| g.reclaimable_bytes).sum();
        let total_redundant_bytes: i64 = groups.iter().map(|g| g.redundant_bytes).sum();

        if let Some(limit) = filter.limit {
            if limit > 0 && groups.len() > limit {
                groups.truncate(limit);
            }
        }
        let returned_groups = groups.len();

        Ok(DuplicateReport {
            total_groups,
            returned_groups,
            actionable_groups,
            protected_only_groups,
            total_redundant_files,
            actionable_redundant_files,
            total_redundant_bytes,
            reclaimable_bytes,
            groups,
        })
    }
}

impl Database {
    pub fn status_uncached(&self) -> DbResult<StatusReport> {
        let tx = self.conn.unchecked_transaction()?;
        self.status_uncached_in_tx(&tx, self.host.as_deref())
    }
    pub fn storage_coverage_matrix_uncached(&self) -> DbResult<StorageCoverageReport> {
        let tx = self.conn.unchecked_transaction()?;
        self.storage_coverage_matrix_uncached_in_tx(&tx)
    }
    pub fn stats_filtered_uncached(&self, f: &StatsFilter) -> DbResult<StatsReport> {
        let tx = self.conn.unchecked_transaction()?;
        self.stats_filtered_uncached_in_tx(&tx, f, self.host.as_deref())
    }
}

impl Database {
    pub fn try_cache_summary_at_path<T: Serialize>(
        path: &Path,
        key: &str,
        generation: i64,
        value: &T,
    ) {
        if let Ok(db) = Self::open(path) {
            let _ = db.write_summary_cache(key, generation, value);
        }
    }
}
