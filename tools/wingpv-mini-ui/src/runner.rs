use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui;

#[derive(Debug, Clone)]
pub struct FindParams {
    pub storage: String,
    pub ext_format: String,
    pub camera: String,
    pub lens: String,
    pub from: String,
    pub to: String,
    pub min_focal: String,
    pub max_focal: String,
    pub min_iso: String,
    pub path_contains: String,
    pub asset_id: String,
    pub role: String,
    pub presence: String,
    pub unbacked: bool,
    pub limit: String,
    pub cursor: String,
    pub page_info: bool,
    pub copy_to: String,
    pub with_companions: bool,
    pub flat: bool,
    pub json_output: bool,
}

impl Default for FindParams {
    fn default() -> Self {
        Self {
            storage: String::new(),
            ext_format: String::new(),
            camera: String::new(),
            lens: String::new(),
            from: String::new(),
            to: String::new(),
            min_focal: String::new(),
            max_focal: String::new(),
            min_iso: String::new(),
            path_contains: String::new(),
            asset_id: String::new(),
            role: String::new(),
            presence: "present".to_string(),
            unbacked: false,
            limit: "100".to_string(),
            cursor: String::new(),
            page_info: false,
            copy_to: String::new(),
            with_companions: true,
            flat: false,
            json_output: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanParams {
    pub storage: String,
    pub full: bool,
    pub cooldown_every: usize,
    pub cooldown_secs: u64,
    pub max_files: String,
}

#[derive(Debug, Clone)]
pub struct ImportParams {
    pub source_dir: String,
    /// Empty means auto-select highest-priority online hot storage in standard mode.
    pub dst_storage_id: String,
    pub subdir: String,
    /// When false, builds standard `wingpv import` args (`--subdir`);
    /// when true, enables advanced `wingpv import` options (`--layout`, `--event`, `--no-camera-dir`, `--no-sidecars`).
    pub advanced_mode: bool,
    pub date_layout: String,
    pub preserve_camera_dir: bool,
    pub include_sidecars: bool,
}

impl Default for ImportParams {
    fn default() -> Self {
        Self {
            source_dir: String::new(),
            dst_storage_id: String::new(),
            subdir: String::new(),
            advanced_mode: false,
            date_layout: "YYYY/YYYY_MM_DD".to_string(),
            preserve_camera_dir: true,
            include_sidecars: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BackupParams {
    /// Empty means all online Managed Backup storages when using `wingpv backup`.
    pub to_storage: String,
    pub from_storage: String,
    /// When true, enables granular `wingpv backup` options (`--no-sidecars`, `--limit`, `--cooldown-every`/`--cooldown-secs`).
    pub advanced_mode: bool,
    pub include_sidecars: bool,
    pub limit: String,
    pub cooldown_every: usize,
    pub cooldown_secs: u64,
}

#[derive(Debug, Clone)]
pub struct QuarantineParams {
    pub storage: String,
    pub to_dir: String,
    pub min_bytes: String,
    pub limit: String,
    pub restore_id: String,
    pub restore_all: bool,
}

impl Default for QuarantineParams {
    fn default() -> Self {
        Self {
            storage: String::new(),
            to_dir: String::new(),
            min_bytes: String::new(),
            limit: "50".to_string(),
            restore_id: String::new(),
            restore_all: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkDerivativesParams {
    pub storage: String,
    pub path_contains: String,
    pub raw_only: bool,
    pub limit: String,
}

impl Default for LinkDerivativesParams {
    fn default() -> Self {
        Self {
            storage: String::new(),
            path_contains: String::new(),
            raw_only: false,
            limit: "30".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PruneMissingParams {
    pub storage: String,
    pub path_contains: String,
    pub show: String,
}

impl Default for PruneMissingParams {
    fn default() -> Self {
        Self {
            storage: String::new(),
            path_contains: String::new(),
            show: "50".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifyParams {
    pub storage: String,
    pub older_than_days: String,
    pub limit: String,
    pub cooldown_every: usize,
    pub cooldown_secs: u64,
}

impl Default for VerifyParams {
    fn default() -> Self {
        Self {
            storage: String::new(),
            older_than_days: String::new(),
            limit: "100".to_string(),
            cooldown_every: 0,
            cooldown_secs: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JournalParams {
    pub op_type: String,
    pub state: String,
    pub incomplete: bool,
    pub limit: String,
}

impl Default for JournalParams {
    fn default() -> Self {
        Self {
            op_type: String::new(),
            state: String::new(),
            incomplete: false,
            limit: "50".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecoverParams {
    pub cleanup_tmp: bool,
    pub storage: String,
    pub min_age_mins: u64,
    pub limit: String,
}

impl Default for RecoverParams {
    fn default() -> Self {
        Self {
            cleanup_tmp: false,
            storage: String::new(),
            min_age_mins: 30,
            limit: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatsCategoryUi {
    #[default]
    Summary,
    Storage,
    Gear,
    Photos,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageStatsUiParams {
    pub by_domain: bool,
    pub by_format: bool,
    pub coverage: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GearStatsUiParams {
    pub history: bool,
    pub cost: bool,
    pub split_extenders: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhotosStatsUiParams {
    pub by_year: bool,
    pub focal: bool,
    pub focal_35mm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsUiParams {
    pub category: StatsCategoryUi,
    pub percent: bool,
    pub storage: StorageStatsUiParams,
    pub gear: GearStatsUiParams,
    pub photos: PhotosStatsUiParams,
}

impl Default for StatsUiParams {
    fn default() -> Self {
        Self {
            category: StatsCategoryUi::Summary,
            percent: true,
            storage: StorageStatsUiParams::default(),
            gear: GearStatsUiParams::default(),
            photos: PhotosStatsUiParams::default(),
        }
    }
}

/// Detect a usable `wingpv` binary without spawning a shell.
pub fn detect_wingpv_binary() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "wingpv.exe"
    } else {
        "wingpv"
    };

    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(dir) = cur_exe.parent() {
            let sibling = dir.join(exe_name);
            if sibling.is_file() {
                return sibling;
            }
            // Also check repo root target/{release,debug} when running from tools/wingpv-mini-ui/target/...
            for ancestor in dir.ancestors().take(6) {
                for profile in ["release", "debug"] {
                    let cand = ancestor.join("target").join(profile).join(exe_name);
                    if cand.is_file() {
                        return cand;
                    }
                }
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        for profile in ["release", "debug"] {
            let cand = cwd.join("target").join(profile).join(exe_name);
            if cand.is_file() {
                return cand;
            }
        }
    }

    PathBuf::from(exe_name)
}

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

fn push_dry_run_or_yes(args: &mut Vec<String>, dry_run: bool) {
    if dry_run {
        args.push("--dry-run".to_string());
    } else {
        args.push("--yes".to_string());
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
    if !params.from_storage.trim().is_empty() {
        args.push(params.from_storage.trim().to_string());
    }
    push_opt_trimmed(&mut args, "--to", &params.to_storage);
    if params.advanced_mode {
        if !params.include_sidecars {
            args.push("--no-sidecars".to_string());
        }
        if let Ok(n) = params.limit.trim().parse::<usize>() {
            if n > 0 {
                args.push("--limit".to_string());
                args.push(n.to_string());
            }
        }
        if params.cooldown_every > 0 && params.cooldown_secs > 0 {
            args.push("--cooldown-every".to_string());
            args.push(params.cooldown_every.to_string());
            args.push("--cooldown-secs".to_string());
            args.push(params.cooldown_secs.to_string());
        }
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
    let st = params.storage.trim();
    let path = params.path_contains.trim();
    if !st.is_empty() {
        args.push(st.to_string());
    }
    if !path.is_empty() {
        args.push("--path".to_string());
        args.push(path.to_string());
    }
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
    let st = params.storage.trim();
    let path = params.path_contains.trim();
    if !st.is_empty() {
        args.push(st.to_string());
    }
    if !path.is_empty() {
        args.push("--path".to_string());
        args.push(path.to_string());
    }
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
    if !params.storage.trim().is_empty() {
        args.push(params.storage.trim().to_string());
    }
    if !params.to_dir.trim().is_empty() {
        args.push("--quarantine-dir".to_string());
        args.push(params.to_dir.trim().to_string());
    }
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
    } else if !params.restore_id.trim().is_empty() {
        args.push("--restore".to_string());
        args.push(params.restore_id.trim().to_string());
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_verify_args(config_path: &Path, params: &VerifyParams, dry_run: bool) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "verify");
    if !params.storage.trim().is_empty() {
        args.push(params.storage.trim().to_string());
    }
    if let Ok(days) = params.older_than_days.trim().parse::<u64>() {
        if days > 0 {
            args.push("--older-than-days".to_string());
            args.push(days.to_string());
        }
    }
    if let Ok(limit) = params.limit.trim().parse::<usize>() {
        if limit > 0 {
            args.push("--limit".to_string());
            args.push(limit.to_string());
        }
    }
    if params.cooldown_every > 0 && params.cooldown_secs > 0 {
        args.push("--cooldown-every".to_string());
        args.push(params.cooldown_every.to_string());
        args.push("--cooldown-secs".to_string());
        args.push(params.cooldown_secs.to_string());
    }
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args
}

pub fn build_journal_args(config_path: &Path, json: bool, params: &JournalParams) -> Vec<String> {
    let mut args = build_simple_args(config_path, json, "journal");
    if !params.op_type.trim().is_empty() {
        args.push("--op-type".to_string());
        args.push(params.op_type.trim().to_string());
    }
    if !params.state.trim().is_empty() {
        args.push("--state".to_string());
        args.push(params.state.trim().to_string());
    }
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
        if !params.storage.trim().is_empty() {
            args.push(params.storage.trim().to_string());
        }
        args.push("--min-age-mins".to_string());
        args.push(params.min_age_mins.to_string());
    }
    if let Ok(n) = params.limit.trim().parse::<usize>() {
        if n > 0 {
            args.push("--limit".to_string());
            args.push(n.to_string());
        }
    }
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
    if !storage.trim().is_empty() {
        args.push(storage.trim().to_string());
    }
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
    if !params.storage.trim().is_empty() {
        args.push(params.storage.trim().to_string());
    }
    if !params.ext_format.trim().is_empty() {
        args.push("--ext".to_string());
        args.push(params.ext_format.trim().to_string());
    }
    if !params.camera.trim().is_empty() {
        args.push("--camera".to_string());
        args.push(params.camera.trim().to_string());
    }
    if !params.lens.trim().is_empty() {
        args.push("--lens".to_string());
        args.push(params.lens.trim().to_string());
    }
    if !params.from.trim().is_empty() {
        args.push("--since".to_string());
        args.push(params.from.trim().to_string());
    }
    if !params.to.trim().is_empty() {
        args.push("--until".to_string());
        args.push(params.to.trim().to_string());
    }
    if !params.min_focal.trim().is_empty() {
        args.push("--min-focal".to_string());
        args.push(params.min_focal.trim().to_string());
    }
    if !params.max_focal.trim().is_empty() {
        args.push("--max-focal".to_string());
        args.push(params.max_focal.trim().to_string());
    }
    if !params.min_iso.trim().is_empty() {
        args.push("--min-iso".to_string());
        args.push(params.min_iso.trim().to_string());
    }
    if !params.path_contains.trim().is_empty() {
        args.push("--path".to_string());
        args.push(params.path_contains.trim().to_string());
    }
    if !params.asset_id.trim().is_empty() {
        args.push("--asset-id".to_string());
        args.push(params.asset_id.trim().to_string());
    }
    if !params.role.trim().is_empty() {
        args.push("--role".to_string());
        args.push(params.role.trim().to_string());
    }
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
    if !params.cursor.trim().is_empty() {
        args.push("--cursor".to_string());
        args.push(params.cursor.trim().to_string());
    }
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
    if !params.storage.trim().is_empty() {
        args.push(params.storage.trim().to_string());
    }
    if params.full {
        args.push("--full".to_string());
    }
    if params.cooldown_every > 0 && params.cooldown_secs > 0 {
        args.push("--cooldown-every".to_string());
        args.push(params.cooldown_every.to_string());
        args.push("--cooldown-secs".to_string());
        args.push(params.cooldown_secs.to_string());
    }
    if let Ok(n) = params.max_files.trim().parse::<usize>() {
        if n > 0 {
            args.push("--max-files".to_string());
            args.push(n.to_string());
        }
    }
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

pub fn build_import_manifest_args(
    config_path: &Path,
    input_path: &Path,
    storage_override: &str,
) -> Vec<String> {
    let mut args = build_simple_args(config_path, false, "manifest");
    args.push("import".to_string());
    if !storage_override.trim().is_empty() {
        args.push("--storage".to_string());
        args.push(storage_override.trim().to_string());
    }
    // Guard positional path against option injection (e.g. filenames starting with '-')
    args.push("--".to_string());
    args.push(input_path.to_string_lossy().into_owned());
    args
}

const MAX_LOG_CHARS: usize = 256 * 1024;

#[derive(Debug, Clone, Default)]
pub struct RunnerSnapshot {
    pub running: bool,
    pub command_line: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_status: Option<String>,
    pub exit_code: Option<i32>,
    /// Optional preview signature for two-step preview -> confirm -> execute workflow.
    pub preview_key: Option<String>,
}

#[derive(Default)]
struct SharedOutput {
    running: bool,
    command_line: String,
    stdout: String,
    stderr: String,
    exit_status: Option<String>,
    exit_code: Option<i32>,
    preview_key: Option<String>,
    child: Option<Child>,
    cancel_requested: bool,
}

/// Non-blocking background runner for `wingpv` CLI commands.
pub struct CommandRunner {
    shared: Arc<Mutex<SharedOutput>>,
}

impl Default for CommandRunner {
    fn default() -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedOutput::default())),
        }
    }
}

impl CommandRunner {
    pub fn is_running(&self) -> bool {
        self.shared.lock().map(|s| s.running).unwrap_or(false)
    }

    pub fn snapshot(&self) -> RunnerSnapshot {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        RunnerSnapshot {
            running: guard.running,
            command_line: guard.command_line.clone(),
            stdout: guard.stdout.clone(),
            stderr: guard.stderr.clone(),
            exit_status: guard.exit_status.clone(),
            exit_code: guard.exit_code,
            preview_key: guard.preview_key.clone(),
        }
    }

    /// Returns `true` when the latest completed run was a dry-run preview matching `expected_key`
    /// and exited cleanly with code 0.
    pub fn has_verified_preview(&self, expected_key: &str) -> bool {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        !guard.running
            && guard.exit_code == Some(0)
            && guard.preview_key.as_deref() == Some(expected_key)
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            if !guard.running {
                guard.command_line.clear();
                guard.stdout.clear();
                guard.stderr.clear();
                guard.exit_status = None;
                guard.exit_code = None;
                guard.preview_key = None;
            }
        }
    }

    pub fn cancel(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            if guard.running {
                guard.cancel_requested = true;
                guard.preview_key = None;
                if let Some(child) = guard.child.as_mut() {
                    if let Err(err) = child.kill() {
                        append_bounded(&mut guard.stderr, &format!("中断に失敗しました: {err}\n"));
                    }
                }
            }
        }
    }

    pub fn spawn(
        &self,
        bin_path: PathBuf,
        args: Vec<String>,
        work_dir: Option<PathBuf>,
        preview_key: Option<String>,
        ctx: egui::Context,
    ) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.running {
                return;
            }
            guard.running = true;
            guard.cancel_requested = false;
            guard.command_line = format!("{} {}", bin_path.display(), args.join(" "));
            guard.stdout.clear();
            guard.stderr.clear();
            guard.exit_status = None;
            guard.exit_code = None;
            guard.preview_key = preview_key;
            guard.child = None;
        }

        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let mut cmd = Command::new(&bin_path);
            cmd.arg(crate::CLI_PROTOCOL_ARG);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Some(dir) = work_dir.filter(|p| !p.as_os_str().is_empty() && p.is_dir()) {
                cmd.current_dir(dir);
            }
            cmd.args(&args)
                .env("NO_COLOR", "1")
                .env("CLICOLOR", "0")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                if guard.cancel_requested {
                    guard.running = false;
                    guard.exit_status = Some("起動前に中断しました".into());
                    drop(guard);
                    ctx.request_repaint();
                    return;
                }
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(err) => {
                    if let Ok(mut guard) = shared.lock() {
                        append_bounded(
                            &mut guard.stderr,
                            &format!(
                                "wingpv の起動に失敗しました ('{}'): {err}\n設定画面で wingpv バイナリパスを確認してください。\n",
                                bin_path.display()
                            ),
                        );
                        guard.running = false;
                        guard.exit_status = Some("起動エラー".to_string());
                        guard.exit_code = None;
                    }
                    ctx.request_repaint();
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            if let Ok(mut guard) = shared.lock() {
                // Cancellation may have arrived while the OS was starting the CLI.
                if guard.cancel_requested {
                    if let Err(err) = child.kill() {
                        append_bounded(&mut guard.stderr, &format!("中断に失敗しました: {err}\n"));
                    }
                }
                guard.child = Some(child);
            }

            let shared_out = Arc::clone(&shared);
            let ctx_out = ctx.clone();
            let t_out = thread::spawn(move || {
                if let Some(pipe) = stdout {
                    stream_pipe(pipe, &shared_out, false, &ctx_out);
                }
            });

            let shared_err = Arc::clone(&shared);
            let ctx_err = ctx.clone();
            let t_err = thread::spawn(move || {
                if let Some(pipe) = stderr {
                    stream_pipe(pipe, &shared_err, true, &ctx_err);
                }
            });

            let _ = t_out.join();
            let _ = t_err.join();

            let (status_text, exit_code) = {
                let mut child_opt = shared.lock().ok().and_then(|mut g| g.child.take());
                match child_opt.as_mut().map(Child::wait) {
                    Some(Ok(st)) => match st.code() {
                        Some(0) => ("完了 (exit 0)".to_string(), Some(0)),
                        Some(code) => (format!("エラー終了 (exit {code})"), Some(code)),
                        None => ("中断されました".to_string(), None),
                    },
                    Some(Err(err)) => (format!("wait error: {err}"), None),
                    None => ("完了".to_string(), None),
                }
            };

            if let Ok(mut guard) = shared.lock() {
                guard.running = false;
                if guard.cancel_requested {
                    guard.exit_status = Some(format!("中断要求あり（{status_text}）"));
                    guard.exit_code = None;
                } else {
                    guard.exit_status = Some(status_text);
                    guard.exit_code = exit_code;
                }
            }
            ctx.request_repaint();
        });
    }
}

fn stream_pipe<R: std::io::Read>(
    pipe: R,
    shared: &Arc<Mutex<SharedOutput>>,
    is_stderr: bool,
    ctx: &egui::Context,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let chunk = String::from_utf8_lossy(&buf);
                let cleaned = strip_ansi_escapes(&chunk);
                let normalized = cleaned.replace("\r\n", "\n").replace('\r', "\n");
                if let Ok(mut guard) = shared.lock() {
                    if is_stderr {
                        append_bounded(&mut guard.stderr, &normalized);
                    } else {
                        append_bounded(&mut guard.stdout, &normalized);
                    }
                }
                ctx.request_repaint();
            }
            Err(_) => break,
        }
    }
}

/// Strip ANSI / VT100 escape sequences (CSI, OSC, and 2-byte ESC codes) so logs remain readable in GUI text views.
pub fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            // CSI: ESC [ ... <0x40..=0x7E>
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... BEL or ESC \
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            // Other 2-byte escape sequence
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn append_bounded(target: &mut String, text: &str) {
    target.push_str(text);
    if target.len() > MAX_LOG_CHARS {
        let mut cut = target.len() - MAX_LOG_CHARS;
        while cut < target.len() && !target.is_char_boundary(cut) {
            cut += 1;
        }
        target.drain(..cut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_cli_args_with_option_injection_guard() {
        let cfg = Path::new(r"C:\test\wing-photovault.toml");
        let import_args = build_import_manifest_args(cfg, Path::new("-tricky.jsonl"), "nas_1");
        assert_eq!(
            import_args,
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "manifest",
                "import",
                "--storage",
                "nas_1",
                "--",
                "-tricky.jsonl",
            ]
        );

        let card = ImportParams {
            source_dir: r"L:\DCIM".into(),
            dst_storage_id: "ssd_hot_j".into(),
            subdir: "haneda".into(),
            advanced_mode: false,
            ..Default::default()
        };
        assert_eq!(
            build_import_args(cfg, &card, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--to",
                "ssd_hot_j",
                "--subdir",
                "haneda",
                "--dry-run",
                "--",
                r"L:\DCIM",
            ]
        );
        assert_eq!(
            build_import_args(cfg, &card, false),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--to",
                "ssd_hot_j",
                "--subdir",
                "haneda",
                "--yes",
                "--",
                r"L:\DCIM",
            ]
        );

        let backup = BackupParams {
            to_storage: "nas_eagle".into(),
            from_storage: "ssd_hot_j".into(),
            ..Default::default()
        };
        assert_eq!(
            build_backup_args(cfg, &backup, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "ssd_hot_j",
                "--to",
                "nas_eagle",
                "--dry-run",
            ]
        );
        assert_eq!(
            build_backup_args(cfg, &backup, false),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "ssd_hot_j",
                "--to",
                "nas_eagle",
                "--yes",
            ]
        );

        let prune = PruneMissingParams {
            storage: "nas_eagle".into(),
            path_contains: "._".into(),
            show: "25".into(),
        };
        assert_eq!(
            build_prune_missing_args(cfg, &prune, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "missing",
                "--prune",
                "nas_eagle",
                "--path",
                "._",
                "--limit",
                "25",
                "--dry-run",
            ]
        );
        // Empty storage MUST still preserve `--path` (never silently drop filter!)
        let prune_all_storages = PruneMissingParams {
            storage: String::new(),
            path_contains: "._".into(),
            show: "25".into(),
        };
        assert_eq!(
            build_prune_missing_args(cfg, &prune_all_storages, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "missing",
                "--prune",
                "--path",
                "._",
                "--limit",
                "25",
                "--dry-run",
            ]
        );

        let link = LinkDerivativesParams {
            storage: "ssd_hot_j".into(),
            path_contains: "Export".into(),
            raw_only: true,
            limit: "30".into(),
        };
        assert_eq!(
            build_link_derivatives_args(cfg, &link, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "derivatives",
                "--link",
                "ssd_hot_j",
                "--path",
                "Export",
                "--raw-only",
                "--limit",
                "30",
                "--dry-run",
            ]
        );
        let link_all_storages = LinkDerivativesParams {
            storage: String::new(),
            path_contains: "Export".into(),
            raw_only: false,
            limit: "30".into(),
        };
        assert_eq!(
            build_link_derivatives_args(cfg, &link_all_storages, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "derivatives",
                "--link",
                "--path",
                "Export",
                "--limit",
                "30",
                "--dry-run",
            ]
        );

        let quar = QuarantineParams {
            storage: "ssd_hot_j".into(),
            to_dir: String::new(),
            min_bytes: "1048576".into(),
            limit: "20".into(),
            restore_id: "42".into(),
            restore_all: false,
        };
        assert_eq!(
            build_quarantine_duplicates_args(cfg, &quar, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "duplicates",
                "--quarantine",
                "ssd_hot_j",
                "--min-bytes",
                "1048576",
                "--limit",
                "20",
                "--dry-run",
            ]
        );
        assert_eq!(
            build_restore_args(cfg, &quar, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "quarantine",
                "--restore",
                "42",
                "--dry-run",
            ]
        );

        let rec = RecoverParams {
            cleanup_tmp: true,
            storage: "ssd_hot_j".into(),
            min_age_mins: 45,
            limit: "10".into(),
        };
        assert_eq!(
            build_recover_args(cfg, &rec, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "journal",
                "--recover",
                "--cleanup-tmp",
                "ssd_hot_j",
                "--min-age-mins",
                "45",
                "--limit",
                "10",
                "--dry-run",
            ]
        );

        let st = StatsUiParams {
            category: StatsCategoryUi::Storage,
            percent: true,
            storage: StorageStatsUiParams {
                by_domain: true,
                by_format: true,
                coverage: true,
            },
            ..Default::default()
        };
        assert_eq!(
            build_stats_args(cfg, false, &st),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "stats",
                "--percent",
                "storage",
                "--by-domain",
                "--by-format",
                "--coverage",
            ]
        );
    }

    #[test]
    fn stats_args_match_all_selectable_ui_states_and_prevent_cross_category_drops() {
        let cfg = Path::new(r"C:\test\wing-photovault.toml");

        for json in [false, true] {
            for percent in [false, true] {
                let mut prefix = vec![
                    "--config".to_string(),
                    r"C:\test\wing-photovault.toml".to_string(),
                ];
                if json {
                    prefix.push("--format".to_string());
                    prefix.push("json".to_string());
                }
                prefix.push("stats".to_string());
                if percent {
                    prefix.push("--percent".to_string());
                }

                // Summary category: emits no subcommand and ignores inactive category options
                let summary = StatsUiParams {
                    category: StatsCategoryUi::Summary,
                    percent,
                    storage: StorageStatsUiParams {
                        by_domain: true,
                        by_format: true,
                        coverage: true,
                    },
                    gear: GearStatsUiParams {
                        history: true,
                        cost: true,
                        split_extenders: true,
                    },
                    photos: PhotosStatsUiParams {
                        by_year: true,
                        focal: true,
                        focal_35mm: true,
                    },
                };
                assert_eq!(build_stats_args(cfg, json, &summary), prefix);

                // Storage category: all 8 option combinations
                for mask in 0u8..8 {
                    let by_domain = (mask & 1) != 0;
                    let by_format = (mask & 2) != 0;
                    let coverage = (mask & 4) != 0;
                    let params = StatsUiParams {
                        category: StatsCategoryUi::Storage,
                        percent,
                        storage: StorageStatsUiParams {
                            by_domain,
                            by_format,
                            coverage,
                        },
                        // Regression: inactive photos/gear flags must never hijack Storage
                        gear: GearStatsUiParams {
                            history: true,
                            cost: true,
                            split_extenders: true,
                        },
                        photos: PhotosStatsUiParams {
                            by_year: true,
                            focal: true,
                            focal_35mm: true,
                        },
                    };
                    let mut expected = prefix.clone();
                    expected.push("storage".to_string());
                    if by_domain {
                        expected.push("--by-domain".to_string());
                    }
                    if by_format {
                        expected.push("--by-format".to_string());
                    }
                    if coverage {
                        expected.push("--coverage".to_string());
                    }
                    assert_eq!(build_stats_args(cfg, json, &params), expected);
                }

                // Gear category: all 8 option combinations
                for mask in 0u8..8 {
                    let history = (mask & 1) != 0;
                    let cost = (mask & 2) != 0;
                    let split_extenders = (mask & 4) != 0;
                    let params = StatsUiParams {
                        category: StatsCategoryUi::Gear,
                        percent,
                        // Regression: inactive storage/photos flags must never hijack Gear
                        storage: StorageStatsUiParams {
                            by_domain: true,
                            by_format: true,
                            coverage: true,
                        },
                        gear: GearStatsUiParams {
                            history,
                            cost,
                            split_extenders,
                        },
                        photos: PhotosStatsUiParams {
                            by_year: true,
                            focal: true,
                            focal_35mm: true,
                        },
                    };
                    let mut expected = prefix.clone();
                    expected.push("gear".to_string());
                    if history {
                        expected.push("--history".to_string());
                    }
                    if cost {
                        expected.push("--cost".to_string());
                    }
                    if split_extenders {
                        expected.push("--split-extenders".to_string());
                    }
                    assert_eq!(build_stats_args(cfg, json, &params), expected);
                }

                // Photos category: all 8 option combinations
                for mask in 0u8..8 {
                    let by_year = (mask & 1) != 0;
                    let focal = (mask & 2) != 0;
                    let focal_35mm = (mask & 4) != 0;
                    let params = StatsUiParams {
                        category: StatsCategoryUi::Photos,
                        percent,
                        // Regression: inactive storage/gear flags must never hijack Photos
                        storage: StorageStatsUiParams {
                            by_domain: true,
                            by_format: true,
                            coverage: true,
                        },
                        gear: GearStatsUiParams {
                            history: true,
                            cost: true,
                            split_extenders: true,
                        },
                        photos: PhotosStatsUiParams {
                            by_year,
                            focal,
                            focal_35mm,
                        },
                    };
                    let mut expected = prefix.clone();
                    expected.push("photos".to_string());
                    if by_year {
                        expected.push("--by-year".to_string());
                    }
                    if focal {
                        expected.push("--focal".to_string());
                    }
                    if focal_35mm {
                        expected.push("--35mm".to_string());
                    }
                    assert_eq!(build_stats_args(cfg, json, &params), expected);
                }
            }
        }
    }

    #[test]
    fn stats_args_parse_and_execute_with_real_wingpv_cli() {
        let exe_name = if cfg!(windows) {
            "wingpv.exe"
        } else {
            "wingpv"
        };
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("repo root");
        let wingpv = ["debug", "release"]
            .iter()
            .map(|p| repo_root.join("target").join(p).join(exe_name))
            .find(|p| p.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "expected built `{exe_name}` in `{}`; run `cargo build -p wing-photovault-cli` first",
                    repo_root.join("target").display()
                )
            });

        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "wingpv_mini_ui_stats_test_{}_{}",
            std::process::id(),
            uniq
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let cfg_path = tmp_dir.join("wing-photovault.toml");
        let db_path = tmp_dir.join("photovault.db");
        let db_toml = db_path.to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            &cfg_path,
            format!(
                "[host]\nid = \"mini-ui-test\"\nname = \"Mini UI Test\"\n\n[general]\ndb_path = \"{db_toml}\"\n"
            ),
        )
        .unwrap();

        let init_out = Command::new(&wingpv)
            .arg(crate::CLI_PROTOCOL_ARG)
            .args(["--config", &cfg_path.to_string_lossy(), "db", "init"])
            .output()
            .expect("spawn wingpv db init");
        assert!(
            init_out.status.success(),
            "wingpv db init failed: {}",
            String::from_utf8_lossy(&init_out.stderr)
        );

        let cases = vec![
            StatsUiParams {
                category: StatsCategoryUi::Summary,
                percent: false,
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Summary,
                percent: true,
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Storage,
                percent: false,
                storage: StorageStatsUiParams::default(),
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Storage,
                percent: true,
                storage: StorageStatsUiParams {
                    by_domain: true,
                    by_format: true,
                    coverage: true,
                },
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Gear,
                percent: false,
                gear: GearStatsUiParams::default(),
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Gear,
                percent: true,
                gear: GearStatsUiParams {
                    history: true,
                    cost: true,
                    split_extenders: true,
                },
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Photos,
                percent: false,
                photos: PhotosStatsUiParams::default(),
                ..Default::default()
            },
            StatsUiParams {
                category: StatsCategoryUi::Photos,
                percent: true,
                photos: PhotosStatsUiParams {
                    by_year: true,
                    focal: true,
                    focal_35mm: true,
                },
                ..Default::default()
            },
        ];

        for params in &cases {
            for json in [false, true] {
                let args = build_stats_args(&cfg_path, json, params);
                let out = Command::new(&wingpv)
                    .arg(crate::CLI_PROTOCOL_ARG)
                    .args(&args)
                    .output()
                    .expect("spawn wingpv stats");
                assert!(
                    out.status.success(),
                    "wingpv failed for args {:?}: status={:?}, stderr={}",
                    args,
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr)
                );
                if json {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(
                        |e| panic!("invalid JSON for args {:?}: {e}\nstdout={stdout}", args),
                    );
                    assert!(parsed.is_object(), "expected JSON object for {:?}", args);
                }
            }
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn import_and_backup_args_preserve_standard_and_advanced_mode_differences() {
        let cfg = Path::new(r"C:\test\wing-photovault.toml");

        // Import standard mode: empty optional fields + option-like source path guarded by `--`
        let std_empty = ImportParams {
            source_dir: "  --dry-run-card  ".into(),
            dst_storage_id: "   ".into(),
            subdir: "".into(),
            advanced_mode: false,
            date_layout: "YYYY-MM-DD".into(),
            preserve_camera_dir: false,
            include_sidecars: false,
        };
        assert_eq!(
            build_import_args(cfg, &std_empty, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--dry-run",
                "--",
                "--dry-run-card",
            ]
        );
        assert_eq!(
            build_import_args(cfg, &std_empty, false),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--yes",
                "--",
                "--dry-run-card",
            ]
        );

        // Import advanced mode: emits --layout, --event (not --subdir), --no-camera-dir, --no-sidecars
        let adv_full = ImportParams {
            source_dir: "-DCIM".into(),
            dst_storage_id: "ssd_hot_j".into(),
            subdir: "tsukuba".into(),
            advanced_mode: true,
            date_layout: "YYYY/MM/YYYY_MM_DD".into(),
            preserve_camera_dir: false,
            include_sidecars: false,
        };
        assert_eq!(
            build_import_args(cfg, &adv_full, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--to",
                "ssd_hot_j",
                "--layout",
                "YYYY/MM/YYYY_MM_DD",
                "--event",
                "tsukuba",
                "--no-camera-dir",
                "--no-sidecars",
                "--dry-run",
                "--",
                "-DCIM",
            ]
        );
        assert_eq!(
            build_import_args(cfg, &adv_full, false),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--to",
                "ssd_hot_j",
                "--layout",
                "YYYY/MM/YYYY_MM_DD",
                "--event",
                "tsukuba",
                "--no-camera-dir",
                "--no-sidecars",
                "--yes",
                "--",
                "-DCIM",
            ]
        );

        // Import advanced mode with empty layout/subdir and preserve/include enabled
        let adv_minimal = ImportParams {
            source_dir: r"L:\DCIM".into(),
            dst_storage_id: "".into(),
            subdir: "   ".into(),
            advanced_mode: true,
            date_layout: " ".into(),
            preserve_camera_dir: true,
            include_sidecars: true,
        };
        assert_eq!(
            build_import_args(cfg, &adv_minimal, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "import",
                "--dry-run",
                "--",
                r"L:\DCIM",
            ]
        );

        // Backup standard mode: empty storages and ignores advanced-only fields
        let bk_std = BackupParams {
            to_storage: " ".into(),
            from_storage: "".into(),
            advanced_mode: false,
            include_sidecars: false,
            limit: "50".into(),
            cooldown_every: 100,
            cooldown_secs: 5,
        };
        assert_eq!(
            build_backup_args(cfg, &bk_std, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "--dry-run",
            ]
        );
        assert_eq!(
            build_backup_args(cfg, &bk_std, false),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "--yes",
            ]
        );

        // Backup advanced mode: emits --no-sidecars, --limit, --cooldown-every/--cooldown-secs
        let bk_adv = BackupParams {
            to_storage: "nas_eagle".into(),
            from_storage: "ssd_hot_j".into(),
            advanced_mode: true,
            include_sidecars: false,
            limit: "200".into(),
            cooldown_every: 500,
            cooldown_secs: 10,
        };
        assert_eq!(
            build_backup_args(cfg, &bk_adv, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "ssd_hot_j",
                "--to",
                "nas_eagle",
                "--no-sidecars",
                "--limit",
                "200",
                "--cooldown-every",
                "500",
                "--cooldown-secs",
                "10",
                "--dry-run",
            ]
        );
        assert_eq!(
            build_backup_args(cfg, &bk_adv, false),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "ssd_hot_j",
                "--to",
                "nas_eagle",
                "--no-sidecars",
                "--limit",
                "200",
                "--cooldown-every",
                "500",
                "--cooldown-secs",
                "10",
                "--yes",
            ]
        );

        // Backup advanced mode with zero limit/cooldown and sidecars included omits those flags
        let bk_adv_zero = BackupParams {
            to_storage: "nas_eagle".into(),
            from_storage: "".into(),
            advanced_mode: true,
            include_sidecars: true,
            limit: "0".into(),
            cooldown_every: 100,
            cooldown_secs: 0,
        };
        assert_eq!(
            build_backup_args(cfg, &bk_adv_zero, true),
            vec![
                "--config",
                r"C:\test\wing-photovault.toml",
                "backup",
                "--to",
                "nas_eagle",
                "--dry-run",
            ]
        );
    }

    #[test]
    fn cancel_before_child_registration_revokes_preview() {
        let runner = CommandRunner::default();
        {
            let mut state = runner.shared.lock().unwrap();
            state.running = true;
            state.preview_key = Some("backup".into());
        }
        runner.cancel();
        let state = runner.shared.lock().unwrap();
        assert!(state.cancel_requested);
        assert!(state.preview_key.is_none());
    }

    #[test]
    fn verifies_two_step_preview_key_and_exit_code() {
        let runner = CommandRunner::default();
        assert!(!runner.has_verified_preview("backup|key1"));

        {
            let mut g = runner.shared.lock().unwrap();
            g.running = false;
            g.exit_code = Some(0);
            g.preview_key = Some("backup|key1".to_string());
        }
        assert!(runner.has_verified_preview("backup|key1"));
        assert!(!runner.has_verified_preview("backup|key2"));

        {
            let mut g = runner.shared.lock().unwrap();
            g.exit_code = Some(1);
        }
        assert!(!runner.has_verified_preview("backup|key1"));
    }

    #[test]
    fn strips_ansi_escape_sequences_cleanly() {
        let raw = "\x1b[2m2026-12-01T13:55:00Z\x1b[0m \x1b[32m INFO\x1b[0m wingpv: scan finished (100 files)\x1b[K\n";
        assert_eq!(
            strip_ansi_escapes(raw),
            "2026-12-01T13:55:00Z  INFO wingpv: scan finished (100 files)\n"
        );
        let osc = "\x1b]0;window title\x07OK\x1b]2;title2\x1b\\!";
        assert_eq!(strip_ansi_escapes(osc), "OK!");
    }
}
