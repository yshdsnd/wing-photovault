mod args;
mod log;
mod params;
mod process;

#[cfg(test)]
mod tests;

pub use args::{
    build_backup_args, build_duplicates_args, build_export_manifest_args, build_find_args,
    build_import_args, build_import_manifest_args, build_journal_args,
    build_link_derivatives_args, build_normalize_lenses_args, build_prune_missing_args,
    build_quarantine_duplicates_args, build_quarantine_list_args, build_recover_args,
    build_restore_args, build_scan_args, build_simple_args, build_stats_args, build_verify_args,
    with_background_flag,
};
pub use params::{
    BackupParams, FindParams, ImportParams, JournalParams, LinkDerivativesParams,
    PruneMissingParams, QuarantineParams, RecoverParams, ScanParams, StatsCategoryUi,
    StatsUiParams, VerifyParams,
};
pub(crate) use process::build_cli_command;
pub use process::{detect_wingpv_binary, CommandRunner};

#[cfg(test)]
pub use log::strip_ansi_escapes;
#[cfg(test)]
pub use params::{GearStatsUiParams, PhotosStatsUiParams, StorageStatsUiParams};
