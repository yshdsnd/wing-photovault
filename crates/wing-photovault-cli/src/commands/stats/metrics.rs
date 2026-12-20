use std::path::Path;

use anyhow::Result;
use serde::de::DeserializeOwned;
use serde::Serialize;
use wing_photovault_core::config::StatsConfig;
use wing_photovault_db::Database;

use crate::common::start_spinner;

pub(crate) fn calc_percent(part: i64, total: i64) -> f64 {
    if total <= 0 || part <= 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

/// Never round partial backup coverage (e.g. 400,959 / 400,960) up to 100.00%.
pub(crate) fn calc_backup_percent(backed_up: i64, total: i64) -> f64 {
    let pct = calc_percent(backed_up, total);
    if total > 0 && backed_up < total && pct >= 99.995 {
        99.99
    } else {
        pct
    }
}

pub(crate) fn round_pct2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub(crate) fn calc_cost_per_shot(price: Option<f64>, count: i64) -> Option<f64> {
    let p = price?;
    if count > 0 {
        Some(p / count as f64)
    } else {
        None
    }
}

pub(crate) fn format_cost_per_shot(cost: f64, currency: &str) -> String {
    if cost >= 100.0 {
        format!("{cost:.0} {currency}/shot")
    } else {
        format!("{cost:.1} {currency}/shot")
    }
}

pub(super) fn resolve_currency(stats_cfg: &StatsConfig) -> &str {
    let trimmed = stats_cfg.currency.trim();
    if trimmed.is_empty() {
        "JPY"
    } else {
        trimmed
    }
}

pub(crate) fn is_extender_label(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("extender ")
        || lower.starts_with("teleconverter ")
        || lower.starts_with("tc-")
        || lower.starts_with("tc ")
}

/// Shared CLI helper for generation-scoped summary cache read / compute / best-effort save.
///
/// Spinner presentation stays in the CLI layer while cache storage and generation fencing
/// remain in `wing-photovault-db`. Intentionally does NOT cover `check`'s separate cache policy.
pub(crate) struct SummaryCacheLoader<'a> {
    pub(crate) db: &'a Database,
    pub(crate) db_path: &'a Path,
    pub(crate) db_gen: i64,
    pub(crate) no_cache: bool,
    pub(crate) quiet: bool,
}

impl<'a> SummaryCacheLoader<'a> {
    pub(crate) fn load_or_compute<T, F>(
        &self,
        cache_key: &str,
        spinner_label: &str,
        compute: F,
    ) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> wing_photovault_db::DbResult<T>,
    {
        if !self.no_cache {
            if let Some(cached) = self.db.read_summary_cache::<T>(cache_key)? {
                return Ok(cached);
            }
            let sp = start_spinner(self.quiet, &format!("{spinner_label}を集計中..."));
            let computed = compute()?;
            sp.finish_and_clear();
            Database::try_cache_summary_at_path(self.db_path, cache_key, self.db_gen, &computed);
            Ok(computed)
        } else {
            let sp = start_spinner(self.quiet, &format!("{spinner_label}を再計算中..."));
            let computed = compute()?;
            sp.finish_and_clear();
            Ok(computed)
        }
    }
}
