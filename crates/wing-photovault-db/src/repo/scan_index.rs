use super::*;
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
        let i = self
            .entries
            .binary_search_by(|entry| self.paths[entry.path.clone()].cmp(path))
            .ok()?;
        let entry = &self.entries[i];
        (entry.byte_size == byte_size && entry.mtime_ns == mtime_ns).then_some(entry.file_id)
    }
}

impl Database {
    pub fn load_scan_index(&self, storage_id: &str) -> DbResult<ScanIndex> {
        // Unconfirmed signatures are only hints. The walker must observe the path,
        // size and mtime before touch_unchanged_files can mark a copy present.
        // Read in rowid order within this storage, then sort the offsets
        // in place. Ordering by path in SQLite can cause random table reads.
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id IS NOT NULL
             FROM files
             WHERE storage_key = (SELECT storage_key FROM storage_config WHERE id=?1) AND presence IN ('present','unconfirmed')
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
        index
            .entries
            .sort_unstable_by(|a, b| paths[a.path.clone()].cmp(&paths[b.path.clone()]));
        Ok(index)
    }
}
