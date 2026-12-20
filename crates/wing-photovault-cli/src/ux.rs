//! CLI help, interactive setup, health checks and import target selection.

mod check;
mod localization;
mod prompt;
mod setup;

use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::StorageTier;

#[cfg(test)]
pub(crate) use check::build_check_report_with_options;
pub(crate) use check::cmd_check;
pub(crate) use localization::{bootstrap_cli_help, localize_cli_command};
pub(crate) use prompt::confirm_yes_no;
pub(crate) use setup::cmd_setup;

/// Auto-select the best online writable local storage for `wingpv import`
/// (preferring `hot` > `warm` > `archive`, then highest `effective_priority()`).
pub fn select_default_import_target(cfg: &Config) -> Option<&StorageConfig> {
    let mut candidates: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.allows_mutation()
                && matches!(
                    s.tier,
                    StorageTier::Hot | StorageTier::Warm | StorageTier::Archive | StorageTier::Inbox
                )
                && s.root.is_dir()
        })
        .collect();
    candidates.sort_by(|a, b| {
        let tier_rank = |t: StorageTier| match t {
            StorageTier::Hot => 0,
            StorageTier::Warm => 1,
            StorageTier::Inbox => 2,
            StorageTier::Archive => 3,
            _ => 4,
        };
        tier_rank(a.tier)
            .cmp(&tier_rank(b.tier))
            .then_with(|| b.effective_priority().cmp(&a.effective_priority()))
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates.into_iter().next()
}
