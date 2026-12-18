//! Product command adapter. All connections originate in the strict v11 lifecycle.
use super::stats::append_stats_asset_where;
use super::*;
use crate::v11::{
    assets::bump_v11_catalog_generation, format_utc_ns, journal::transition_journal_state_in_tx,
    now_utc_ns, V11Database,
};
mod catalog;
mod reports;
mod retention;
mod selection;
mod writes;

pub struct Catalog {
    pub(super) inner: V11Database,
    host: Option<String>,
}

impl std::ops::Deref for Catalog {
    type Target = V11Database;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Catalog {
    pub fn bump_catalog_generation(&self) -> DbResult<i64> {
        let tx = self.inner.conn.unchecked_transaction()?;
        let g = bump_v11_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(g)
    }
    fn wrap(db: DbResult<V11Database>) -> DbResult<Self> {
        let inner=db.map_err(|e|match e {
            DbError::UnsupportedSchema(reason)=>DbError::UnsupportedSchema(format!("{reason}. Expected v11. For a closed v10 catalog use wingpv-migrate and wingpv-cutover with a new output.")),
            e=>e,
        })?;
        Ok(Self { inner, host: None })
    }
    /// Snapshots do not inherit the identity-bound cutover gate.
    pub fn validate_restore_source(path: &Path) -> DbResult<()> {
        let db = Self::wrap(V11Database::open_snapshot_read_only(path))?;
        if db
            .inner
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM source_migrations)", [], |r| {
                r.get::<_, bool>(0)
            })?
        {
            return Err(DbError::InvalidInput(
                "converted snapshot requires independent cutover authorization".into(),
            ));
        }
        let mut errors = db.integrity_check()?;
        errors.extend(db.foreign_key_check()?);
        if !errors.is_empty() {
            return Err(DbError::InvalidInput(errors.join("; ")));
        }
        Ok(())
    }
    pub fn open(path: &Path) -> DbResult<Self> {
        Self::wrap(V11Database::open(path))
    }
    pub fn open_preview(path: &Path) -> DbResult<Self> {
        Self::wrap(V11Database::open_preview(path))
    }
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        Self::wrap(V11Database::open_product_read_only(path))
    }
    pub fn open_in_memory() -> DbResult<Self> {
        Self::wrap(V11Database::create_in_memory())
    }
    pub fn create_new(path: &Path) -> DbResult<Self> {
        Self::wrap(V11Database::create_new(path))
    }
    pub fn with_host(mut self, id: &str) -> Self {
        self.host = Some(id.into());
        self
    }

    pub fn upsert_storage(
        &self,
        s: &StorageConfig,
        host: &str,
        status: StorageStatus,
    ) -> DbResult<()> {
        self.inner
            .upsert_storage_config(s, status == StorageStatus::Retired)?;
        self.inner.upsert_storage_mount(&s.id, host, &s.root)?;
        if status != StorageStatus::Retired {
            self.inner.probe_mount_live(&s.id, host, false)?;
        }
        Ok(())
    }
    pub fn get_storage_volume_id(&self, id: &str) -> DbResult<Option<String>> {
        Ok(self.inner.get_storage_config(id)?.and_then(|s| s.volume_id))
    }
    pub fn set_storage_volume_id(&self, id: &str, vid: &str) -> DbResult<()> {
        self.inner.register_storage_volume_id(id, vid)?;
        Ok(())
    }
    pub fn upsert_scanned_batch(
        &mut self,
        items: &[UpsertFileInput],
        run: i64,
    ) -> DbResult<(u64, u64)> {
        let r = self.inner.upsert_scanned_batch(items, run)?;
        Ok((r.added, r.updated))
    }
    pub fn status(&self) -> DbResult<StatusReport> {
        self.inner.status(self.host.as_deref())
    }
    pub fn stats(&self) -> DbResult<StatsReport> {
        self.inner.stats(self.host.as_deref())
    }
    pub fn stats_filtered(&self, f: &StatsFilter) -> DbResult<StatsReport> {
        self.inner.stats_filtered(f, self.host.as_deref())
    }
    pub fn status_uncached(&self) -> DbResult<StatusReport> {
        let tx = self.inner.conn.unchecked_transaction()?;
        self.inner.status_uncached_in_tx(&tx, self.host.as_deref())
    }
    pub fn storage_coverage_matrix_uncached(&self) -> DbResult<StorageCoverageReport> {
        let tx = self.inner.conn.unchecked_transaction()?;
        self.inner.storage_coverage_matrix_uncached_in_tx(&tx)
    }
    pub fn stats_filtered_uncached(&self, f: &StatsFilter) -> DbResult<StatsReport> {
        let tx = self.inner.conn.unchecked_transaction()?;
        self.inner
            .stats_filtered_uncached_in_tx(&tx, f, self.host.as_deref())
    }
    pub fn refresh_standard_summaries(&self) -> DbResult<()> {
        self.inner
            .refresh_standard_summaries(self.host.as_deref())?;
        Ok(())
    }
    pub fn try_cache_summary_at_path<T: Serialize>(
        path: &Path,
        key: &str,
        generation: i64,
        value: &T,
    ) {
        if let Ok(db) = Self::open(path) {
            let _ = db.inner.write_summary_cache(key, generation, value);
        }
    }
    pub fn batch_update_journal_states(
        &mut self,
        updates: &[(i64, JournalState, Option<&str>, Option<&str>)],
    ) -> DbResult<usize> {
        let tx = self.inner.conn.transaction()?;
        let now = now_utc_ns()?;
        for &(id, state, hash, error) in updates {
            transition_journal_state_in_tx(&tx, id, state, hash, error, now)?;
        }
        tx.commit()?;
        Ok(updates.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_quarantine_protects_missing_rows_and_display_does_not_grant_access() {
        let mut db = Catalog::open_in_memory().unwrap().with_host("unmounted");
        db.inner.conn.execute_batch(
            "INSERT INTO storage_config(storage_key,id,media_type,tier,created_at,updated_at,retired)
             VALUES (1,'hot','ssd','hot',1,1,0);
             INSERT INTO files(id,storage_key,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,
                               role,presence,created_at,updated_at)
             VALUES (1,1,'a.jpg','a.jpg','a','.jpg',5,1,'deleted','missing',1,1),
                    (2,1,'b.jpg','b.jpg','b','.jpg',5,1,'original','missing',1,1);"
        ).unwrap();
        let absolute = std::env::temp_dir().join("held.jpg");
        for (kind, outcome) in [("quarantine", "trashed"), ("trash", "deleted")] {
            db.inner.conn.execute(
                "INSERT INTO retention_history(kind,legacy_id,source_file,source_content,storage,original_path,
                    original_role,held_path,last_copy,hash_algo,hash_hex,bytes,reason,entered,outcome)
                 VALUES (?1,1,1,1,'hot','a.jpg','original',?2,0,'blake3','abc',5,'test',1,?3)",
                params![kind,absolute.to_string_lossy(),outcome]
            ).unwrap();
        }
        assert_eq!(
            db.list_quarantine_for_display(false, None).unwrap()[0].quarantine_path,
            absolute.to_string_lossy()
        );
        assert!(db.list_quarantine_records(false, None).is_err());
        assert!(db.list_trash_records(false, false, "", None).is_err());
        assert_eq!(
            db.list_trash_for_display(false, false, "", None)
                .unwrap()
                .len(),
            1
        );
        for dry_run in [true, false] {
            let report = db
                .prune_missing(&PruneMissingFilter::default(), dry_run)
                .unwrap();
            assert_eq!((report.matched_files, report.skipped_quarantined), (1, 1));
            assert_eq!(report.deleted_files, u64::from(!dry_run));
        }
        assert!(db
            .get_file_role_and_presence("hot", "a.jpg")
            .unwrap()
            .is_some());
        assert!(db
            .get_file_role_and_presence("hot", "b.jpg")
            .unwrap()
            .is_none());
    }
}
