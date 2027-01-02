use super::runs::validate_scan_run_for_write_in_tx;
use crate::database::FileIdentity;
use crate::error::{DbError, DbResult};
use crate::repo::{file_ops, schema::IDENTITY_CACHE, storage};
use crate::{Database, Relocation};
use rusqlite::{params, Transaction, TransactionBehavior};
use std::ops::ControlFlow;
use std::path::Path;

const IDENTITY_CACHE_BATCH_SIZE: usize = 256;

// A link count other than one cannot identify which directory entry was renamed.
fn token(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || storage::is_symlink_or_reparse(&meta) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(&file).ok()?;
        if info.number_of_links() != 1 || info.file_index() == 0 || info.volume_serial_number() == 0
        {
            return None;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().ok()?.nlink() != 1 {
            return None;
        }
    }
    if !cfg!(any(unix, windows)) {
        return None;
    }
    let identity = FileIdentity::from_file(&file)?;
    let birth = file.metadata().ok()?.created().ok();
    serde_json::to_string(&(identity, birth)).ok()
}

impl Database {
    fn flush_scan_identity_batch(
        &self,
        host: &str,
        sk: i64,
        run: i64,
        batch: &mut Vec<(i64, String, i64, i64, Option<String>)>,
    ) -> DbResult<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        validate_scan_run_for_write_in_tx(&tx, run)?;
        {
            let mut insert=tx.prepare("INSERT OR REPLACE INTO scan_identity
                SELECT id,?1,?2,content_id,last_verified_at,rel_path,storage_key FROM files
                WHERE id=?3 AND storage_key=?4 AND rel_path=?5 AND last_verified_at=?6 AND content_id=?7 AND last_seen_scan_id=?8")?;
            for (id, rel, verified, cid, identity) in batch.drain(..) {
                insert.execute(params![host, identity, id, sk, rel, verified, cid, run])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // Seed existing catalogs on their first complete scan. Only open uncached or
    // re-hashed files. No write lock is held while walking the observed paths.
    pub(super) fn cache_scan_identities_with_control<F>(
        &self,
        host: &str,
        run: i64,
        root: &Path,
        mut on_progress: F,
    ) -> DbResult<bool>
    where
        F: FnMut(u64, u64) -> ControlFlow<()>,
    {
        let (sk, _) = validate_scan_run_for_write_in_tx(&self.conn, run)?;
        let valid:bool=self.conn.query_row("SELECT EXISTS(SELECT 1 FROM storage_mounts m JOIN mount_probe p USING(storage_key,host_id)
            WHERE storage_key=?1 AND host_id=?2 AND root_path=?3 AND p.state='online')",params![sk,host,root.to_string_lossy()],|r|r.get(0))?;
        if !valid {
            return Err(DbError::InvalidInput("scan mount changed".into()));
        }
        self.conn.execute_batch(IDENTITY_CACHE)?;
        let mut candidates = Vec::new();
        {
            let mut stmt=self.conn.prepare("SELECT f.id,f.rel_path,f.last_verified_at,f.content_id
                FROM files f LEFT JOIN scan_identity i ON i.file_id=f.id
                WHERE f.storage_key=?1 AND f.last_seen_scan_id=?2 AND f.presence='present'
                AND f.last_verified_at IS NOT NULL AND f.content_id IS NOT NULL
                AND (i.file_id IS NULL OR i.host<>?3 OR i.verified<>f.last_verified_at
                  OR i.content_id<>f.content_id OR i.rel_path<>f.rel_path OR i.storage_key<>f.storage_key)")?;
            let mut rows = stmt.query(params![sk, run, host])?;
            while let Some(row) = rows.next()? {
                candidates.push((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ));
            }
        }
        let total = candidates.len() as u64;
        if total == 0 {
            return Ok(true);
        }
        let mut batch = Vec::with_capacity(IDENTITY_CACHE_BATCH_SIZE);
        let mut done: u64 = 0;
        for (id, rel, verified, cid) in candidates {
            if on_progress(done, total).is_break() {
                self.flush_scan_identity_batch(host, sk, run, &mut batch)?;
                return Ok(false);
            }
            let identity = storage::validate_safe_rel_path(&rel)
                .ok()
                .and_then(|_| token(&root.join(&rel)));
            batch.push((id, rel, verified, cid, identity));
            done += 1;
            if batch.len() >= IDENTITY_CACHE_BATCH_SIZE {
                self.flush_scan_identity_batch(host, sk, run, &mut batch)?;
            }
        }
        self.flush_scan_identity_batch(host, sk, run, &mut batch)?;
        Ok(!on_progress(done, total).is_break())
    }

    #[allow(dead_code)]
    pub(super) fn cache_scan_identities(&self, host: &str, run: i64, root: &Path) -> DbResult<()> {
        self.cache_scan_identities_with_control(host, run, root, |_, _| ControlFlow::Continue(()))?;
        Ok(())
    }
}

struct Pair {
    old: i64,
    new: i64,
    old_path: String,
    new_path: String,
    old_storage: String,
    new_storage: String,
    identity: Option<String>,
    algo: String,
    hash: String,
    size: u64,
    unique: bool,
}

impl Pair {
    fn confirmed(&self, root: &Path) -> bool {
        let Some(id) = &self.identity else {
            return false;
        };
        let Ok(old) = storage::ensure_path_contained_in_root(root, &self.old_path, false) else {
            return false;
        };
        let Ok(new) = storage::ensure_path_contained_in_root(root, &self.new_path, true) else {
            return false;
        };
        // Only re-read a uniquely matched rename, never an entire collection.
        token(&new).as_ref() == Some(id)
            && file_ops::hash_file_with_algo(&new, file_ops::parse_hash_algo(&self.algo))
                .is_ok_and(|(size, hash)| size == self.size && hash == self.hash)
            && token(&new).as_ref() == Some(id)
            && std::fs::symlink_metadata(old)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }
}

// A newly inserted, hashed row and a missing row with the same content are
// candidates. Content alone never establishes that two file identities coincide.
pub(super) fn reconcile(
    tx: &Transaction<'_>,
    run: i64,
    sk: i64,
    host: &str,
    root: &Path,
    now: i64,
) -> DbResult<Vec<Relocation>> {
    let (_, start) = validate_scan_run_for_write_in_tx(tx, run)?;
    let mount_matches: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM storage_mounts m
         JOIN mount_probe p USING(storage_key,host_id) JOIN storage_config s USING(storage_key)
         WHERE m.storage_key=?1 AND m.host_id=?2 AND m.root_path=?3 AND p.state='online'
         AND (s.volume_id IS NULL OR trim(s.volume_id)=p.detected_id))",
        params![sk, host, root.to_string_lossy()],
        |r| r.get(0),
    )?;
    if !mount_matches {
        return Err(DbError::InvalidInput(
            "scan mount changed before reconciliation".into(),
        ));
    }
    let mut stmt = tx.prepare(
        "SELECT o.id,n.id,o.rel_path,n.rel_path,a.id,b.id,c.hash_algo,c.hash_hex,c.byte_size,
          NOT EXISTS(SELECT 1 FROM files x WHERE x.content_id=o.content_id AND x.id NOT IN (o.id,n.id)),
          CASE WHEN o.storage_key=n.storage_key AND o.updated_at=?1 AND o.asset_id IS n.asset_id
           AND o.role=n.role AND i.host=?2 AND j.host=?2 AND i.token=j.token
           AND i.content_id=o.content_id AND i.rel_path=o.rel_path AND i.storage_key=o.storage_key
           AND i.verified=o.last_verified_at AND j.verified=n.last_verified_at
           AND j.content_id=n.content_id AND j.rel_path=n.rel_path AND j.storage_key=n.storage_key
           AND NOT EXISTS(SELECT 1 FROM journal_pending WHERE file_id IN (n.id,o.id))
           AND NOT EXISTS(SELECT 1 FROM retention_history WHERE source_file IN (n.id,o.id))
           AND n.id NOT IN (SELECT file_id FROM journal_history WHERE file_id IS NOT NULL)
          THEN i.token END
         FROM files o JOIN files n ON n.content_id=o.content_id
         JOIN contents c ON c.id=o.content_id JOIN storage_config a ON a.storage_key=o.storage_key
         JOIN storage_config b ON b.storage_key=n.storage_key
         LEFT JOIN scan_identity i ON i.file_id=o.id LEFT JOIN scan_identity j ON j.file_id=n.id
         WHERE o.presence='missing' AND n.presence='present'
           AND ((n.last_seen_scan_id=?3 AND n.storage_key=?4 AND n.created_at>=?5)
             OR (o.storage_key=?4 AND o.updated_at=?1 AND n.storage_key<>?4
                 AND n.created_at>o.last_seen_at AND EXISTS(
                   SELECT 1 FROM scan_runs sr WHERE sr.id=n.last_seen_scan_id
                   AND sr.mode IN ('full','incremental') AND sr.status='completed'
                   AND sr.storage_key=n.storage_key AND n.created_at>=sr.started_at)))
           AND n.last_verified_at=n.created_at AND n.last_seen_at=n.created_at
           AND c.hash_algo IN ('blake3','sha256') AND length(c.hash_hex)=64
           AND c.byte_size=n.byte_size AND c.byte_size=o.byte_size
           AND o.role NOT IN ('deleted','trashed','quarantined')
           AND c.hash_hex NOT GLOB '*[^0-9a-fA-F]*'
         ORDER BY a.id,o.rel_path,n.rel_path",
    )?;
    let pairs = stmt
        .query_map(params![now, host, run, sk, start], |r| {
            Ok(Pair {
                old: r.get(0)?,
                new: r.get(1)?,
                old_path: r.get(2)?,
                new_path: r.get(3)?,
                old_storage: r.get(4)?,
                new_storage: r.get(5)?,
                algo: r.get(6)?,
                hash: r.get(7)?,
                size: r.get(8)?,
                unique: r.get(9)?,
                identity: r.get(10)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = Vec::new();
    for pair in pairs {
        let check = pair.unique && pair.identity.is_some();
        let reconciled = check && pair.confirmed(root);
        if check && !reconciled {
            // A late change invalidates this scan's evidence for pruning as well.
            tx.execute("UPDATE files SET presence='unconfirmed',last_verified_at=NULL,mtime_ns=-1 WHERE id=?1",[pair.new])?;
        }
        if reconciled {
            // Preserve the original ID and all its references. Remove only the
            // freshly inserted scan row, never a file on disk.
            let fields:(String,String,String,i64,Option<i64>,i64)=tx.query_row(
                "SELECT file_name,file_stem,ext,mtime_ns,ctime_ns,last_verified_at FROM files WHERE id=?1",
                [pair.new],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?;
            tx.execute("DELETE FROM files WHERE id=?1", [pair.new])?;
            tx.execute("UPDATE files SET rel_path=?1,file_name=?2,file_stem=?3,ext=?4,mtime_ns=?5,ctime_ns=?6,
                last_verified_at=?7,last_seen_at=?7,last_seen_scan_id=?8,presence='present' WHERE id=?9",
                params![pair.new_path,fields.0,fields.1,fields.2,fields.3,fields.4,fields.5,run,pair.old])?;
            tx.execute(
                "UPDATE scan_identity SET rel_path=?1,verified=?2 WHERE file_id=?3",
                params![pair.new_path, fields.5, pair.old],
            )?;
        }
        result.push(Relocation {
            old_path: format!("{}:/{}", pair.old_storage, pair.old_path),
            new_path: format!("{}:/{}", pair.new_storage, pair.new_path),
            reconciled,
            evidence: if reconciled {
                "volume/file ID + verified content"
            } else if check {
                "revalidation failed; rescan required"
            } else if pair.unique {
                "matching content only"
            } else {
                "ambiguous copies"
            }
            .into(),
        });
    }
    Ok(result)
}
