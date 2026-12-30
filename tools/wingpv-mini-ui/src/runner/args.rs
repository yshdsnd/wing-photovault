use std::path::Path;

use super::params::{
    BackupParams, FindParams, ImportParams, JournalParams, LinkDerivativesParams,
    PruneMissingParams, QuarantineParams, RecoverParams, ScanParams, StatsCategoryUi,
    StatsUiParams, VerifyParams,
};

/// Build safe argv vectors for `wingpv` invocations (never concatenated into a shell string).
pub fn build_simple_args(config_path: &Path, json: bool, subcommand: &str) -> Vec<String> {
    let mut args = vec![
        "--config".to_string(),
        config_path.to_string_lossy().into_owned(),
    ];
    if json {
        args.push("--format".to_string());
        args.push("json".to_string());
    }
    args.push(subcommand.to_string());
    args
}

fn push_opt_trimmed(args: &mut Vec<String>, flag: &str, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        args.push(flag.to_string());
        args.push(trimmed.to_string());
    }
}

fn push_positional_trimmed(args: &mut Vec<String>, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        args.push(trimmed.to_string());
    }
}

fn push_dry_run_or_yes(args: &mut Vec<String>, dry_run: bool) {
    if dry_run {
        args.push("--dry-run".to_string());
    } else {
        args.push("--yes".to_string());
    }
}

fn push_cooldown_args(args: &mut Vec<String>, cooldown_every: usize, cooldown_secs: u64) {
    if cooldown_every > 0 && cooldown_secs > 0 {
        args.push("--cooldown-every".to_string());
        args.push(cooldown_every.to_string());
        args.push("--cooldown-secs".to_string());
        args.push(cooldown_secs.to_string());
    }
}

fn push_positive_usize(args: &mut Vec<String>, flag: &str, raw: &str) {
    if let Ok(n) = raw.trim().parse::<usize>() {
        if n > 0 {
            args.push(flag.to_string());
            args.push(n.to_string());
        }
    }
}

/// Build arguments for `wingpv import` in standard or advanced mode.
///
/// Mode differences (preserved intentionally):
/// - Standard mode (`advanced_mode == false`): emits `--subdir` (if non-empty) and omits
///   `--layout`, `--no-camera-dir`, and `--no-sidecars`.
/// - Advanced mode (`advanced_mode == true`): emits `--layout`, `--event` (for `subdir`),
///   `--no-camera-dir` (when `!preserve_camera_dir`), and `--no-sidecars` (when `!include_sidecars`).
/// - Both modes share `--to`, `--dry-run` / `--yes`, and `-- <source_dir>`.
pub fn build_import_args(config_path: &Path, params: &ImportParams, dry_run: bool) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "import");
    push_opt_trimmed(&mut args, "--to", &params.dst_storage_id);
    if params.advanced_mode {
        push_opt_trimmed(&mut args, "--layout", &params.date_layout);
        push_opt_trimmed(&mut args, "--event", &params.subdir);
        if !params.preserve_camera_dir {
            args.push("--no-camera-dir".to_string());
        }
        if !params.include_sidecars {
            args.push("--no-sidecars".to_string());
        }
    } else {
        push_opt_trimmed(&mut args, "--subdir", &params.subdir);
    }
    push_dry_run_or_yes(&mut args, dry_run);
    args.push("--".to_string());
    args.push(params.source_dir.trim().to_string());
    args
}

/// Build arguments for `wingpv backup` in standard or advanced mode.
///
/// Mode differences (preserved intentionally):
/// - Standard mode (`advanced_mode == false`): omits `--no-sidecars`, `--limit`, and `--cooldown-*`.
/// - Advanced mode (`advanced_mode == true`): emits `--no-sidecars` (when `!include_sidecars`),
///   `--limit` (when parsed `> 0`), and `--cooldown-every` / `--cooldown-secs` (when both `> 0`).
/// - Both modes share optional positional `<from_storage>`, `--to`, and `--dry-run` / `--yes`.
pub fn build_backup_args(config_path: &Path, params: &BackupParams, dry_run: bool) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "backup");
    push_positional_trimmed(&mut args, &params.from_storage);
    push_opt_trimmed(&mut args, "--to", &params.to_storage);
    if params.advanced_mode {
        if !params.include_sidecars {
            args.push("--no-sidecars".to_string());
        }
        push_positive_usize(&mut args, "--limit", &params.limit);
        push_cooldown_args(&mut args, params.cooldown_every, params.cooldown_secs);
    }
    push_dry_run_or_yes(&mut args, dry_run);
    args
}

pub fn build_normalize_lenses_args(config_path: &Path, json: bool, dry_run: bool) -> Vec<String> {
    let mut args = build_simple_args(config_path, json, "db");
    args.push("normalize-lenses".to_string());
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_link_derivatives_args(
    config_path: &Path,
    params: &LinkDerivativesParams,
    dry_run: bool,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "derivatives");
    args.push("--link".to_string());
    push_positional_trimmed(&mut args, &params.storage);
    push_opt_trimmed(&mut args, "--path", &params.path_contains);
    if params.raw_only {
        args.push("--raw-only".to_string());
    }
    if let Ok(n) = params.limit.trim().parse::<usize>() {
        args.push("--limit".to_string());
        args.push(n.to_string());
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_prune_missing_args(
    config_path: &Path,
    params: &PruneMissingParams,
    dry_run: bool,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "missing");
    args.push("--prune".to_string());
    push_positional_trimmed(&mut args, &params.storage);
    push_opt_trimmed(&mut args, "--path", &params.path_contains);
    if let Ok(n) = params.show.trim().parse::<usize>() {
        args.push("--limit".to_string());
        args.push(n.to_string());
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_quarantine_duplicates_args(
    config_path: &Path,
    params: &QuarantineParams,
    dry_run: bool,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "duplicates");
    args.push("--quarantine".to_string());
    push_positional_trimmed(&mut args, &params.storage);
    push_opt_trimmed(&mut args, "--quarantine-dir", &params.to_dir);
    if let Ok(b) = params.min_bytes.trim().parse::<u64>() {
        if b > 0 {
            args.push("--min-bytes".to_string());
            args.push(b.to_string());
        }
    }
    if let Ok(n) = params.limit.trim().parse::<usize>() {
        args.push("--limit".to_string());
        args.push(n.to_string());
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_quarantine_list_args(config_path: &Path) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "quarantine");
    args.push("--list".to_string());
    args
}

pub fn build_restore_args(
    config_path: &Path,
    params: &QuarantineParams,
    dry_run: bool,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "quarantine");
    if params.restore_all {
        args.push("--restore-all".to_string());
    } else {
        push_opt_trimmed(&mut args, "--restore", &params.restore_id);
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_verify_args(config_path: &Path, params: &VerifyParams, dry_run: bool) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "verify");
    push_positional_trimmed(&mut args, &params.storage);
    if let Ok(days) = params.older_than_days.trim().parse::<u64>() {
        if days > 0 {
            args.push("--older-than-days".to_string());
            args.push(days.to_string());
        }
    }
    push_positive_usize(&mut args, "--limit", &params.limit);
    push_cooldown_args(&mut args, params.cooldown_every, params.cooldown_secs);
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_journal_args(config_path: &Path, json: bool, params: &JournalParams) -> Vec<String> {
    let mut args = build_simple_args(config_path, json, "journal");
    push_opt_trimmed(&mut args, "--op-type", &params.op_type);
    push_opt_trimmed(&mut args, "--state", &params.state);
    if params.incomplete {
        args.push("--incomplete".to_string());
    }
    if let Ok(n) = params.limit.trim().parse::<usize>() {
        args.push("--limit".to_string());
        args.push(n.to_string());
    }
    args
}

pub fn build_recover_args(
    config_path: &Path,
    params: &RecoverParams,
    dry_run: bool,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "journal");
    args.push("--recover".to_string());
    if params.cleanup_tmp {
        args.push("--cleanup-tmp".to_string());
        push_positional_trimmed(&mut args, &params.storage);
        args.push("--min-age-mins".to_string());
        args.push(params.min_age_mins.to_string());
    }
    push_positive_usize(&mut args, "--limit", &params.limit);
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_stats_args(config_path: &Path, json: bool, params: &StatsUiParams) -> Vec<String> {
    let mut args = build_simple_args(config_path, json, "stats");
    if params.percent {
        args.push("--percent".to_string());
    }
    match params.category {
        StatsCategoryUi::Summary => {}
        StatsCategoryUi::Storage => {
            args.push("storage".to_string());
            if params.storage.by_domain {
                args.push("--by-domain".to_string());
            }
            if params.storage.by_format {
                args.push("--by-format".to_string());
            }
            if params.storage.coverage {
                args.push("--coverage".to_string());
            }
        }
        StatsCategoryUi::Gear => {
            args.push("gear".to_string());
            if params.gear.history {
                args.push("--history".to_string());
            }
            if params.gear.cost {
                args.push("--cost".to_string());
            }
            if params.gear.split_extenders {
                args.push("--split-extenders".to_string());
            }
        }
        StatsCategoryUi::Photos => {
            args.push("photos".to_string());
            if params.photos.by_year {
                args.push("--by-year".to_string());
            }
            if params.photos.focal {
                args.push("--focal".to_string());
            }
            if params.photos.focal_35mm {
                args.push("--35mm".to_string());
            }
        }
    }
    args
}

pub fn build_duplicates_args(
    config_path: &Path,
    json: bool,
    storage: &str,
    include_backups: bool,
    limit: usize,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, json, "duplicates");
    push_positional_trimmed(&mut args, storage);
    if include_backups {
        args.push("--include-backups".to_string());
    }
    args.push("--limit".to_string());
    args.push(limit.to_string());
    args
}

/// Build `wingpv find` arguments.
/// `copy_mode`: `None` = search only, `Some(true)` = copy dry-run preview, `Some(false)` = copy execute.
pub fn build_find_args(
    config_path: &Path,
    params: &FindParams,
    copy_mode: Option<bool>,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, params.json_output, "find");
    push_positional_trimmed(&mut args, &params.storage);
    push_opt_trimmed(&mut args, "--ext", &params.ext_format);
    push_opt_trimmed(&mut args, "--camera", &params.camera);
    push_opt_trimmed(&mut args, "--lens", &params.lens);
    push_opt_trimmed(&mut args, "--since", &params.from);
    push_opt_trimmed(&mut args, "--until", &params.to);
    push_opt_trimmed(&mut args, "--min-focal", &params.min_focal);
    push_opt_trimmed(&mut args, "--max-focal", &params.max_focal);
    push_opt_trimmed(&mut args, "--min-iso", &params.min_iso);
    push_opt_trimmed(&mut args, "--path", &params.path_contains);
    push_opt_trimmed(&mut args, "--asset-id", &params.asset_id);
    push_opt_trimmed(&mut args, "--role", &params.role);
    if !params.presence.trim().is_empty() && params.presence != "present" {
        args.push("--presence".to_string());
        args.push(params.presence.trim().to_string());
    }
    if params.unbacked {
        args.push("--unbacked".to_string());
    }
    if let Ok(n) = params.limit.trim().parse::<i64>() {
        if n > 0 {
            args.push("--limit".to_string());
            args.push(n.to_string());
        }
    }
    push_opt_trimmed(&mut args, "--cursor", &params.cursor);
    if params.page_info {
        args.push("--page-info".to_string());
    }
    if let Some(dry_run) = copy_mode {
        if !params.copy_to.trim().is_empty() {
            args.push("--copy-to".to_string());
            args.push(params.copy_to.trim().to_string());
            if params.with_companions {
                args.push("--with-companions".to_string());
            }
            if params.flat {
                args.push("--flat".to_string());
            }
            if dry_run {
                args.push("--dry-run".to_string());
            }
        }
    }
    args
}

pub fn build_scan_args(config_path: &Path, params: &ScanParams) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "scan");
    push_positional_trimmed(&mut args, &params.storage);
    if params.full {
        args.push("--full".to_string());
    }
    push_cooldown_args(&mut args, params.cooldown_every, params.cooldown_secs);
    push_positive_usize(&mut args, "--max-files", &params.max_files);
    args
}

pub fn build_export_manifest_args(
    config_path: &Path,
    storage_id: &str,
    output_path: &Path,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "manifest");
    args.push("export".to_string());
    args.push("--storage".to_string());
    args.push(storage_id.trim().to_string());
    args.push("--output".to_string());
    args.push(output_path.to_string_lossy().into_owned());
    args
}

/// Insert `--background` immediately after leading global options (`--config`, `--format`, etc.)
/// unless `--dry-run` / `-n` is present (ADR 0013 §1 forbids combining `--background` with dry-run).
pub fn with_background_flag(mut args: Vec<String>) -> Vec<String> {
    if args.iter().any(|a| a == "--dry-run" || a == "-n") {
        return args;
    }
    if args.iter().any(|a| a == "--background" || a == "-b") {
        return args;
    }
    let mut insert_at = 0;
    while insert_at < args.len() {
        let tok = args[insert_at].as_str();
        if tok == "--config" || tok == "-c" || tok == "--format" || tok == "--lang" {
            insert_at = (insert_at + 2).min(args.len());
            continue;
        }
        if tok.starts_with("--config=")
            || tok.starts_with("--format=")
            || tok.starts_with("--lang=")
        {
            insert_at += 1;
            continue;
        }
        break;
    }
    args.insert(insert_at, "--background".to_string());
    args
}

pub fn build_import_manifest_args(
    config_path: &Path,
    input_path: &Path,
    storage_override: &str,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "manifest");
    args.push("import".to_string());
    push_opt_trimmed(&mut args, "--storage", storage_override);
    // Guard positional path against option injection (e.g. filenames starting with '-')
    args.push("--".to_string());
    args.push(input_path.to_string_lossy().into_owned());
    args
}
