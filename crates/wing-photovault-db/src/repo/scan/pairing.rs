use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;
use wing_photovault_core::model::sidecar_parent_stem;

use crate::error::DbResult;
use crate::model::{PairReport, SidecarConflict, SidecarLinkReport};
use crate::repo::storage::require_storage_key;
use crate::Database;

fn parent_dir_of(rel_path: &str) -> &str {
    match rel_path.rfind('/') {
        Some(idx) => &rel_path[..idx],
        None => "",
    }
}

impl Database {
    // -----------------------------------------------------------------------
    // RAW + JPEG Pairing (merges via D4 `merge_assets` with permanent redirects)
    // -----------------------------------------------------------------------

    /// Pair unambiguous same-directory, same-stem RAW + JPEG files on `storage_id` into a single
    /// Asset, merging the JPEG's Asset into the RAW's Asset via `merge_assets` (preserving
    /// permanent `asset_redirects` and recomputing B2 `chosen` representative).
    ///
    /// Ambiguous groups (multiple distinct RAW or JPEG assets for the same `(dir, stem)`) or
    /// curation/override/pending-journal conflicts are skipped safely rather than force-merged.
    pub fn pair_raw_jpeg_assets(&self, storage_id: &str) -> DbResult<PairReport> {
        let sk = require_storage_key(&self.conn, storage_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT f.rel_path, f.file_stem, f.asset_id, c.media_kind, lower(c.format)
             FROM files f
             JOIN contents c ON c.id = f.content_id
             WHERE f.storage_key = ?1
               AND f.presence = 'present'
               AND f.asset_id IS NOT NULL
               AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
               AND (c.media_kind = 'raw' OR lower(c.format) IN ('jpg', 'jpeg'))",
        )?;

        // Group by (parent_dir_lower, file_stem_lower) -> (raw_asset_ids, jpeg_asset_ids)
        let mut groups: BTreeMap<(String, String), (BTreeSet<i64>, BTreeSet<i64>)> = BTreeMap::new();
        let mut rows = stmt.query(params![sk])?;
        while let Some(r) = rows.next()? {
            let rel_path: String = r.get(0)?;
            let stem: String = r.get(1)?;
            let aid: i64 = r.get(2)?;
            let kind: String = r.get(3)?;
            let dir = parent_dir_of(&rel_path).to_ascii_lowercase();
            let key = (dir, stem.to_ascii_lowercase());
            let entry = groups.entry(key).or_default();
            if kind == "raw" {
                entry.0.insert(aid);
            } else {
                entry.1.insert(aid);
            }
        }
        drop(rows);
        drop(stmt);

        // Aggregate all per-directory 1:1 candidate edges globally by Asset ID before merging so a
        // shared JPEG Asset copied across multiple directories never transitively merges distinct RAWs.
        let mut report = PairReport::default();
        let mut candidate_edges: BTreeSet<(i64, i64)> = BTreeSet::new();
        for (_key, (raw_ids, jpg_ids)) in groups {
            if raw_ids.is_empty() || jpg_ids.is_empty() {
                continue;
            }
            if raw_ids.len() > 1 || jpg_ids.len() > 1 {
                report.ambiguous_skipped += 1;
                continue;
            }
            let raw_aid = *raw_ids.iter().next().unwrap();
            let jpg_aid = *jpg_ids.iter().next().unwrap();
            if raw_aid == jpg_aid {
                continue;
            }
            candidate_edges.insert((raw_aid, jpg_aid));
        }

        let mut raw_to_jpgs: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        let mut jpg_to_raws: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for &(raw_aid, jpg_aid) in &candidate_edges {
            raw_to_jpgs.entry(raw_aid).or_default().insert(jpg_aid);
            jpg_to_raws.entry(jpg_aid).or_default().insert(raw_aid);
        }

        for (raw_aid, jpg_aid) in candidate_edges {
            // Skip any Asset participating in >1 candidate pairing across directories.
            if raw_to_jpgs.get(&raw_aid).is_none_or(|s| s.len() != 1)
                || jpg_to_raws.get(&jpg_aid).is_none_or(|s| s.len() != 1)
            {
                report.ambiguous_skipped += 1;
                continue;
            }
            // Never merge a JPEG-side Asset that already owns a RAW content into another RAW Asset.
            let jpg_already_has_raw: bool = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM asset_contents ac
                    JOIN contents c ON c.id = ac.content_id
                    WHERE ac.asset_id = ?1 AND c.media_kind = 'raw'
                 )",
                params![jpg_aid],
                |r| r.get(0),
            )?;
            if jpg_already_has_raw {
                report.ambiguous_skipped += 1;
                continue;
            }
            // Never merge a new JPEG Asset into a RAW-side Asset that already owns a different JPEG content.
            let raw_already_has_jpeg: bool = self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM asset_contents ac
                    JOIN contents c ON c.id = ac.content_id
                    WHERE ac.asset_id = ?1 AND lower(c.format) IN ('jpg', 'jpeg')
                 )",
                params![raw_aid],
                |r| r.get(0),
            )?;
            if raw_already_has_jpeg {
                report.ambiguous_skipped += 1;
                continue;
            }
            match self.merge_assets(jpg_aid, raw_aid) {
                Ok(_) => report.pairs_merged += 1,
                Err(_) => report.ambiguous_skipped += 1,
            }
        }
        Ok(report)
    }

    // -----------------------------------------------------------------------
    // Sidecar (.xmp/.thm) & Companion Video Linking
    // -----------------------------------------------------------------------

    /// Link unlinked sidecars (`.xmp`, `.thm`) on `storage_id` to their unambiguous parent media
    /// Asset in the same directory, respecting the B1 0/1-parent invariant (reports `SidecarConflict`
    /// if a sidecar's `content_id` already belongs to a different Asset).
    pub fn link_sidecar_files(&self, storage_id: &str) -> DbResult<SidecarLinkReport> {
        let sk = require_storage_key(&self.conn, storage_id)?;

        // 1. Build (dir_lower, stem_lower) -> Set<asset_id> of present primary media files on `sk`.
        let mut parent_map: HashMap<(String, String), BTreeSet<i64>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.rel_path, f.file_stem, f.asset_id
                 FROM files f
                 JOIN contents c ON c.id = f.content_id
                 WHERE f.storage_key = ?1
                   AND f.presence = 'present'
                   AND f.asset_id IS NOT NULL
                   AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
                   AND c.media_kind IN ('raw', 'image', 'video')",
            )?;
            let mut rows = stmt.query(params![sk])?;
            while let Some(r) = rows.next()? {
                let rel_path: String = r.get(0)?;
                let stem: String = r.get(1)?;
                let aid: i64 = r.get(2)?;
                let key = (
                    parent_dir_of(&rel_path).to_ascii_lowercase(),
                    stem.to_ascii_lowercase(),
                );
                parent_map.entry(key).or_default().insert(aid);
            }
        }

        // 2. Scan unlinked sidecar files on `sk`.
        let mut sidecars: Vec<(i64, String, String, i64)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.id, f.rel_path, f.file_name, f.content_id
                 FROM files f
                 JOIN contents c ON c.id = f.content_id
                 WHERE f.storage_key = ?1
                   AND f.presence = 'present'
                   AND f.asset_id IS NULL
                   AND f.content_id IS NOT NULL
                   AND f.role NOT IN ('deleted', 'trashed', 'quarantined')
                   AND lower(c.format) IN ('xmp', 'thm')
                 ORDER BY f.id ASC",
            )?;
            let mut rows = stmt.query(params![sk])?;
            while let Some(r) = rows.next()? {
                sidecars.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
            }
        }

        let mut report = SidecarLinkReport::default();
        for (file_id, rel_path, file_name, content_id) in sidecars {
            let Some(stem) = sidecar_parent_stem(&file_name) else {
                report.unmatched_or_ambiguous += 1;
                continue;
            };
            let key = (
                parent_dir_of(&rel_path).to_ascii_lowercase(),
                stem.to_ascii_lowercase(),
            );
            let Some(candidates) = parent_map.get(&key) else {
                report.unmatched_or_ambiguous += 1;
                continue;
            };
            if candidates.len() != 1 {
                report.unmatched_or_ambiguous += 1;
                continue;
            }
            let target_aid = *candidates.iter().next().unwrap();

            if let Some(existing_owner) = self.get_content_asset(content_id)? {
                if existing_owner != target_aid {
                    report.conflicts.push(SidecarConflict {
                        file_id,
                        storage_id: storage_id.to_string(),
                        rel_path,
                        candidate_asset_id: target_aid,
                        existing_asset_ids: vec![existing_owner],
                    });
                    continue;
                }
            }

            self.bind_file_to_asset(file_id, target_aid)?;
            report.linked += 1;
        }

        Ok(report)
    }
}
