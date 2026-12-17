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
