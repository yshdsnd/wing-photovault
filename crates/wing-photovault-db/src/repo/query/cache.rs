use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{de::DeserializeOwned, Serialize};

use crate::error::{DbError, DbResult};
use crate::repo::schema::read_and_validate_catalog_generation;
use crate::repo::time::now_utc_ns;
use crate::Database;

impl Database {
    /// Read a cached summary for `cache_key` ONLY if its stored `generation` matches the
    /// current `catalog_generation`.
    pub fn read_summary_cache<T: DeserializeOwned>(&self, cache_key: &str) -> DbResult<Option<T>> {
        let gen = read_and_validate_catalog_generation(&self.conn)?;
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT payload_json FROM summary_cache WHERE cache_key = ?1 AND generation = ?2",
                params![cache_key, gen],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => {
                let parsed = serde_json::from_str(&json).map_err(|e| {
                    DbError::InvalidInput(format!(
                        "corrupt summary_cache payload for '{cache_key}': {e}"
                    ))
                })?;
                Ok(Some(parsed))
            }
            None => Ok(None),
        }
    }

    /// Write a cached summary with `computed_at = now_utc_ns()` (SQLite `INTEGER`, no temp triggers),
    /// only if `catalog_generation` still equals `expected_generation`.
    pub fn write_summary_cache<T: Serialize>(
        &self,
        cache_key: &str,
        expected_generation: i64,
        value: &T,
    ) -> DbResult<bool> {
        let payload = serde_json::to_string(value).map_err(|e| {
            DbError::InvalidInput(format!("failed to serialize summary '{cache_key}': {e}"))
        })?;
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let cur_gen = read_and_validate_catalog_generation(&tx)?;
        if cur_gen != expected_generation {
            tx.rollback()?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO summary_cache (cache_key, generation, payload_json, computed_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(cache_key) DO UPDATE SET
                 generation = excluded.generation,
                 payload_json = excluded.payload_json,
                 computed_at = excluded.computed_at",
            params![cache_key, expected_generation, payload, now],
        )?;
        tx.commit()?;
        Ok(true)
    }
}
