use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::model::{AccessMode, BackupMode, HashAlgorithm, MediaType, StorageTier};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub host: HostConfig,
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub scan: ScanConfig,
    #[serde(default)]
    pub hash: HashConfig,
    #[serde(default)]
    pub performance: PerformanceConfig,
    #[serde(default)]
    pub exif: ExifConfig,
    #[serde(default)]
    pub stats: StatsConfig,
    #[serde(default)]
    pub trash: TrashConfig,
    #[serde(default)]
    pub jobs: JobsConfig,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub storages: Vec<StorageConfig>,
}

/// `[trash]` configuration controlling reversible trash retention and cleanup policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashConfig {
    /// Retention period in days before a trashed file is considered expired (`0` = never expires).
    #[serde(default = "default_trash_retention_days")]
    pub retention_days: u32,
    /// When `false` (default), expired items are only surfaced as notifications in `trash` / `check`.
    /// When `true`, explicit or automated cleanup policies may purge expired items.
    #[serde(default)]
    pub auto_clean: bool,
}

impl Default for TrashConfig {
    fn default() -> Self {
        Self {
            retention_days: default_trash_retention_days(),
            auto_clean: false,
        }
    }
}

fn default_trash_retention_days() -> u32 {
    90
}

/// `[jobs]` configuration for Phase 6 job ledger, background opt-in, and history retention.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobsConfig {
    /// Optional custom path for the dedicated job ledger SQLite DB (`jobs.db`).
    /// Defaults to `<catalog_db_parent>/<catalog_db_stem>-jobs.db` when omitted.
    #[serde(default)]
    pub db_path: Option<PathBuf>,
    /// Opt-in default background execution for interactive TTY invocations (always FG when false).
    #[serde(default)]
    pub default_background: bool,
    /// Retention period in days for completed/cancelled job history (`0` = keep indefinitely).
    #[serde(default = "default_jobs_retention_days")]
    pub retention_days: u32,
    /// Minimum number of most recent completed/cancelled jobs to always retain during purge.
    #[serde(default = "default_jobs_keep_recent")]
    pub keep_recent: usize,
    /// Backpressure cap on queued jobs before rejecting new submissions (Fail Closed).
    #[serde(default = "default_max_queued_jobs")]
    pub max_queued_jobs: usize,
    /// Maximum number of background/scheduled jobs running concurrently.
    #[serde(default = "default_max_concurrent_jobs")]
    pub max_concurrent_jobs: usize,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            db_path: None,
            default_background: false,
            retention_days: default_jobs_retention_days(),
            keep_recent: default_jobs_keep_recent(),
            max_queued_jobs: default_max_queued_jobs(),
            max_concurrent_jobs: default_max_concurrent_jobs(),
        }
    }
}

fn default_jobs_retention_days() -> u32 {
    30
}

fn default_jobs_keep_recent() -> usize {
    500
}

fn default_max_queued_jobs() -> usize {
    10
}

fn default_max_concurrent_jobs() -> usize {
    2
}

/// `[schedule]` configuration for periodic background maintenance tasks (Phase 6-6b).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleConfig {
    /// Master switch for periodic scheduling (`true` by default; no tasks run until configured).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Periodic task definitions (`[[schedule.tasks]]`).
    #[serde(default)]
    pub tasks: Vec<ScheduleTaskConfig>,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tasks: Vec::new(),
        }
    }
}

/// Single periodic task definition (`[[schedule.tasks]]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleTaskConfig {
    /// Unique task identifier (`1..=64` ASCII `[A-Za-z0-9_-]`, not starting with `-`).
    pub id: String,
    /// Allowlisted operation type: `"scan"`, `"verify"`, or `"backup"`.
    pub op: String,
    /// Whether this task is active (`true` by default).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Recurrence interval (e.g. `"30m"`, `"6h"`, `"1d"`, `"7d"`, or plain seconds).
    pub every: String,
    /// Optional target storage ID (or `storage:prefix` for `verify`/`backup`).
    #[serde(default)]
    pub target: Option<String>,
    /// Required destination Managed Backup storage ID for `backup` tasks.
    #[serde(default)]
    pub to: Option<String>,
    /// Optional `--max-duration` budget (`scan` / `verify` only).
    #[serde(default)]
    pub max_duration: Option<String>,
    /// When `true`, enqueue the task with `--ac-power-only` (Fail Closed).
    #[serde(default)]
    pub ac_power_only: bool,
    /// Optional `--cooldown-every` setting.
    #[serde(default)]
    pub cooldown_every: Option<usize>,
    /// Optional `--cooldown-secs` setting.
    #[serde(default)]
    pub cooldown_secs: Option<u64>,
    /// Optional `--older-than-days` setting (`verify` only).
    #[serde(default)]
    pub older_than_days: Option<u64>,
    /// Optional `--full` flag (`scan` only).
    #[serde(default)]
    pub full: bool,
    /// Stop auto-triggering after this many consecutive `failed` runs (default: 3).
    #[serde(default = "default_max_consecutive_failures")]
    pub max_consecutive_failures: u32,
}

fn default_max_consecutive_failures() -> u32 {
    3
}

fn is_valid_schedule_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    #[serde(default = "default_host_id")]
    pub id: String,
    #[serde(default = "default_host_name")]
    pub name: String,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            id: default_host_id(),
            name: default_host_name(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    #[serde(default = "default_log_dir")]
    pub log_dir: PathBuf,
    /// Display language for CLI help & summaries: `"auto"` (default), `"en"`, or `"ja"` (`"jp"` alias).
    #[serde(default = "default_lang")]
    pub lang: String,
    #[serde(default = "default_image_exts")]
    pub image_exts: Vec<String>,
    #[serde(default = "default_video_exts")]
    pub video_exts: Vec<String>,
    #[serde(default = "default_sidecar_exts")]
    pub sidecar_exts: Vec<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            db_path: default_db_path(),
            log_dir: default_log_dir(),
            lang: default_lang(),
            image_exts: default_image_exts(),
            video_exts: default_video_exts(),
            sidecar_exts: default_sidecar_exts(),
        }
    }
}

/// Resolved UI / CLI display language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLang {
    En,
    Ja,
}

impl UiLang {
    pub fn parse_explicit(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower == "ja" || lower == "jp" || lower.starts_with("ja_") || lower.starts_with("ja-") {
            Some(Self::Ja)
        } else if lower == "en" || lower.starts_with("en_") || lower.starts_with("en-") {
            Some(Self::En)
        } else {
            None
        }
    }

    /// Resolve effective language:
    /// 1. Explicit CLI `--lang` override (when not `"auto"`)
    /// 2. `WINGPV_LANG` environment variable (when not `"auto"`)
    /// 3. `[general].lang` from config (when not `"auto"`)
    /// 4. System locale environment variables (`LC_ALL`, `LC_MESSAGES`, `LANG`)
    /// 5. Fallback to English (`UiLang::En`)
    pub fn resolve(cli_override: Option<&str>, config_lang: Option<&str>) -> Self {
        if let Some(raw) = cli_override {
            if let Some(l) = Self::parse_explicit(raw) {
                return l;
            }
        }
        if let Ok(env_lang) = std::env::var("WINGPV_LANG") {
            if let Some(l) = Self::parse_explicit(&env_lang) {
                return l;
            }
        }
        if let Some(raw) = config_lang {
            if let Some(l) = Self::parse_explicit(raw) {
                return l;
            }
        }
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                if let Some(l) = Self::parse_explicit(&val) {
                    return l;
                }
            }
        }
        Self::En
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanConfig {
    #[serde(default = "default_true")]
    pub incremental: bool,
    #[serde(default)]
    pub follow_symlinks: bool,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            incremental: true,
            follow_symlinks: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HashConfig {
    #[serde(default)]
    pub algorithm: HashAlgorithm,
    #[serde(default = "default_true")]
    pub partial_hash_enabled: bool,
}

impl Default for HashConfig {
    fn default() -> Self {
        Self {
            algorithm: HashAlgorithm::Blake3,
            partial_hash_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceConfig {
    /// Optional dedicated I/O concurrency for NVMe SSDs; falls back to `ssd_io_workers` when omitted.
    #[serde(default)]
    pub nvme_io_workers: Option<usize>,
    #[serde(default = "default_ssd_workers")]
    pub ssd_io_workers: usize,
    #[serde(default = "default_hdd_workers")]
    pub hdd_io_workers: usize,
    #[serde(default = "default_nas_workers")]
    pub nas_io_workers: usize,
    #[serde(default)]
    pub cpu_workers: usize,
    #[serde(default = "default_db_batch_size")]
    pub db_batch_size: usize,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            nvme_io_workers: None,
            ssd_io_workers: default_ssd_workers(),
            hdd_io_workers: default_hdd_workers(),
            nas_io_workers: default_nas_workers(),
            cpu_workers: 0,
            db_batch_size: default_db_batch_size(),
        }
    }
}

impl PerformanceConfig {
    pub fn workers_for(&self, media: MediaType) -> usize {
        let n = match media {
            MediaType::Nvme => self.nvme_io_workers.unwrap_or(self.ssd_io_workers),
            MediaType::Ssd => self.ssd_io_workers,
            MediaType::Hdd | MediaType::Removable => self.hdd_io_workers,
            MediaType::Nas => self.nas_io_workers,
        };
        n.max(1)
    }

    /// Resolve effective I/O worker concurrency for a specific storage, honoring any
    /// per-storage `io_workers` override before falling back to the media-type default.
    pub fn workers_for_storage(&self, storage: &StorageConfig) -> usize {
        storage
            .io_workers
            .map(|n| n.max(1))
            .unwrap_or_else(|| self.workers_for(storage.media))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExifBackend {
    #[default]
    Auto,
    Native,
    ExifTool,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExifConfig {
    #[serde(default)]
    pub backend: ExifBackend,
    #[serde(default)]
    pub exiftool_path: String,
    #[serde(default = "default_true")]
    pub persistent_exiftool: bool,
    #[serde(default)]
    pub lens_aliases: HashMap<String, String>,
}

impl Default for ExifConfig {
    fn default() -> Self {
        Self {
            backend: ExifBackend::Auto,
            exiftool_path: String::new(),
            persistent_exiftool: true,
            lens_aliases: HashMap::new(),
        }
    }
}

/// Optional fun/personal statistics settings (e.g. purchase prices for `--cost-per-shot`
/// and sensor crop factors for 35mm-equivalent focal length statistics).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsConfig {
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default)]
    pub camera_prices: HashMap<String, f64>,
    #[serde(default)]
    pub lens_prices: HashMap<String, f64>,
    #[serde(default)]
    pub camera_crop_factors: HashMap<String, f64>,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self {
            currency: default_currency(),
            camera_prices: HashMap::new(),
            lens_prices: HashMap::new(),
            camera_crop_factors: HashMap::new(),
        }
    }
}

/// Remote CLI binary invoked over SSH for NAS local manifest scanning (Phase 6-7).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteScanBinaryKind {
    #[default]
    WingpvAgent,
    Wingpv,
}

/// Optional SSH remote local-scan configuration attached to `[[storages]]` (Phase 6-7).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteScanConfig {
    pub ssh_host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_hosts_file: Option<PathBuf>,
    #[serde(default)]
    pub binary_kind: RemoteScanBinaryKind,
    pub remote_bin: String,
    pub remote_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_state_cache: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_since: Option<String>,
    #[serde(default = "default_true")]
    pub native_exif: bool,
    #[serde(default)]
    pub cooldown_every: usize,
    #[serde(default)]
    pub cooldown_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub id: String,
    pub root: PathBuf,
    pub media: MediaType,
    pub tier: StorageTier,
    #[serde(default)]
    pub access_mode: AccessMode,
    #[serde(default)]
    pub backup_mode: BackupMode,
    #[serde(default)]
    pub failure_domain: Option<String>,
    /// Logical backup domain for sharding one backup line across multiple NAS/HDDs
    /// (independent of `failure_domain`; falls back to `failure_domain`, then `id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_domain: Option<String>,
    /// When `true`, freezes new backup writes to this storage (e.g. a full NAS) while keeping it
    /// active for backup coverage counts, verification, and `backup --restore`.
    #[serde(default)]
    pub sealed: bool,
    /// Minimum free disk space guard in GB before writing new backup files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_gb: Option<u64>,
    /// Optional volume identity matched against `<root>/.wing-volume-id` (Fail Closed guard for removable USB HDDs).
    #[serde(default)]
    pub volume_id: Option<String>,
    /// Optional explicit storage priority (higher = preferred for duplicate keep & read source).
    /// When omitted, `effective_priority()` derives a sensible default from `(tier, media)`:
    /// e.g. Hot+NVMe (100) > Hot+SSD (85) > Warm+NVMe (80) > Warm+SSD (65) > Archive+HDD (30).
    #[serde(default)]
    pub priority: Option<i32>,
    /// Optional per-storage I/O worker count override (e.g. higher for ZFS 10GbE NAS, lower for ARM NAS).
    /// When omitted, falls back to `[performance]`'s media-type default (`workers_for(media)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_workers: Option<usize>,
    /// Optional shared physical I/O contention group (e.g. two partitions on one HDD or two shares
    /// on one NAS). Defaults to the storage `id` when omitted or blank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_group: Option<String>,
    #[serde(default)]
    pub exclude_paths: Vec<PathBuf>,
    /// Optional SSH configuration for NAS local manifest scanning (`wingpv manifest remote-scan`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_scan: Option<RemoteScanConfig>,
}

impl StorageConfig {
    /// Effective priority score for this storage (explicit `priority` if set, otherwise derived from `tier` and `media`).
    pub fn effective_priority(&self) -> i32 {
        if let Some(p) = self.priority {
            return p;
        }
        let tier_base = match self.tier {
            StorageTier::Hot => 80,
            StorageTier::Warm => 60,
            StorageTier::Archive => 30,
            StorageTier::Inbox => 20,
            StorageTier::Backup => 10,
            StorageTier::Quarantine => 0,
        };
        let media_bonus = match self.media {
            MediaType::Nvme => 20,
            MediaType::Ssd => 5,
            MediaType::Hdd | MediaType::Nas | MediaType::Removable => 0,
        };
        tier_base + media_bonus
    }

    /// Effective logical backup domain (`backup_domain` -> `failure_domain` -> `id`).
    pub fn effective_backup_domain(&self) -> &str {
        self.backup_domain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.failure_domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(self.id.as_str())
    }

    /// Effective physical I/O contention group (`io_group` when non-empty, else `id`).
    pub fn effective_io_group(&self) -> &str {
        self.io_group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.id.as_str())
    }

    /// Core invariant (Fail Closed): read_only or external backup storages are never mutable by WING.
    pub fn allows_mutation(&self) -> bool {
        self.access_mode == AccessMode::Managed && self.backup_mode != BackupMode::External
    }

    /// Whether new backup files may be written to this storage (`allows_mutation() && !sealed`).
    pub fn allows_backup_write(&self) -> bool {
        self.allows_mutation() && !self.sealed
    }

    /// Core invariant: read_only, backup tier, or external backup storages are excluded from duplicate quarantine.
    pub fn allows_duplicate_quarantine(&self) -> bool {
        self.allows_mutation() && self.tier != StorageTier::Backup
    }
}

impl Config {
    pub fn load(path: &Path) -> CoreResult<Self> {
        let raw = fs::read_to_string(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let cfg: Config = toml::from_str(&raw).map_err(|source| CoreError::ConfigParse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> CoreResult<()> {
        if self.host.id.trim().is_empty() {
            return Err(CoreError::ConfigInvalid("host.id must not be empty".into()));
        }
        let lang_norm = self.general.lang.trim().to_ascii_lowercase();
        if !matches!(lang_norm.as_str(), "" | "auto" | "en" | "ja" | "jp") {
            return Err(CoreError::ConfigInvalid(format!(
                "general.lang '{}' is invalid; expected one of: auto, en, ja, jp",
                self.general.lang
            )));
        }
        let mut ids = HashSet::new();
        for s in &self.storages {
            if s.id.trim().is_empty() {
                return Err(CoreError::ConfigInvalid(
                    "storage id must not be empty".into(),
                ));
            }
            if !ids.insert(s.id.as_str()) {
                return Err(CoreError::ConfigInvalid(format!(
                    "duplicate storage id: {}",
                    s.id
                )));
            }
            // Fail Closed: external backups must never be configured as writable/managed
            if s.backup_mode == BackupMode::External && s.access_mode != AccessMode::ReadOnly {
                return Err(CoreError::ConfigInvalid(format!(
                    "storage '{}' has backup_mode = 'external' and must set access_mode = 'read_only'",
                    s.id
                )));
            }
            if s.io_workers == Some(0) {
                return Err(CoreError::ConfigInvalid(format!(
                    "storage '{}' has io_workers = 0; must be >= 1 (or omitted for default)",
                    s.id
                )));
            }
            if let Some(ref rc) = s.remote_scan {
                crate::remote_scan::validate_remote_scan_config(&s.id, rc)
                    .map_err(CoreError::ConfigInvalid)?;
            }
        }
        for (name, &price) in &self.stats.camera_prices {
            if !price.is_finite() || price < 0.0 {
                return Err(CoreError::ConfigInvalid(format!(
                    "stats.camera_prices['{name}'] must be a finite non-negative number"
                )));
            }
        }
        for (name, &price) in &self.stats.lens_prices {
            if !price.is_finite() || price < 0.0 {
                return Err(CoreError::ConfigInvalid(format!(
                    "stats.lens_prices['{name}'] must be a finite non-negative number"
                )));
            }
        }
        for (name, &factor) in &self.stats.camera_crop_factors {
            if !factor.is_finite() || factor <= 0.0 {
                return Err(CoreError::ConfigInvalid(format!(
                    "stats.camera_crop_factors['{name}'] must be a finite positive number"
                )));
            }
        }
        if self.jobs.max_queued_jobs == 0 {
            return Err(CoreError::ConfigInvalid(
                "jobs.max_queued_jobs must be >= 1".into(),
            ));
        }
        if self.jobs.max_concurrent_jobs == 0 {
            return Err(CoreError::ConfigInvalid(
                "jobs.max_concurrent_jobs must be >= 1".into(),
            ));
        }
        if self.jobs.retention_days > 0 {
            let valid_cutoff = chrono::TimeDelta::try_days(i64::from(self.jobs.retention_days))
                .and_then(|d| chrono::Utc::now().checked_sub_signed(d))
                .and_then(|dt| dt.timestamp_nanos_opt());
            if valid_cutoff.is_none() {
                return Err(CoreError::ConfigInvalid(format!(
                    "jobs.retention_days={} is out of representable timestamp range",
                    self.jobs.retention_days
                )));
            }
        }
        let mut task_ids = HashSet::new();
        for task in &self.schedule.tasks {
            if !is_valid_schedule_task_id(&task.id) {
                return Err(CoreError::ConfigInvalid(format!(
                    "schedule task id '{}' is invalid (use 1..=64 ASCII letters, digits, '_', or '-', not starting with '-')",
                    task.id
                )));
            }
            if !task_ids.insert(task.id.as_str()) {
                return Err(CoreError::ConfigInvalid(format!(
                    "duplicate schedule task id: '{}'",
                    task.id
                )));
            }
            let op = task.op.as_str();
            if !matches!(op, "scan" | "verify" | "backup") {
                return Err(CoreError::ConfigInvalid(format!(
                    "schedule task '{}' has unsupported op '{}' (allowed: scan, verify, backup)",
                    task.id, task.op
                )));
            }
            crate::platform::parse_schedule_interval(&task.every).map_err(|e| {
                CoreError::ConfigInvalid(format!(
                    "schedule task '{}' has invalid every '{}': {e}",
                    task.id, task.every
                ))
            })?;
            if task.max_consecutive_failures == 0 {
                return Err(CoreError::ConfigInvalid(format!(
                    "schedule task '{}' max_consecutive_failures must be >= 1",
                    task.id
                )));
            }
            if let Some(raw_dur) = task.max_duration.as_deref() {
                if !matches!(op, "scan" | "verify") {
                    return Err(CoreError::ConfigInvalid(format!(
                        "schedule task '{}' (op='{}') does not support max_duration",
                        task.id, task.op
                    )));
                }
                crate::platform::parse_duration_spec(raw_dur).map_err(|e| {
                    CoreError::ConfigInvalid(format!(
                        "schedule task '{}' has invalid max_duration '{}': {e}",
                        task.id, raw_dur
                    ))
                })?;
            }
            if let Some(target) = task.target.as_deref() {
                if target.trim().is_empty() || target.starts_with('-') {
                    return Err(CoreError::ConfigInvalid(format!(
                        "schedule task '{}' has invalid target '{target}'",
                        task.id
                    )));
                }
                if op == "scan" {
                    if target.contains([':', '/', '\\']) {
                        return Err(CoreError::ConfigInvalid(format!(
                            "schedule task '{}' (op='scan') target must be a storage ID without path prefix: '{target}'",
                            task.id
                        )));
                    }
                    if !self.storages.is_empty() && !self.storages.iter().any(|s| s.id == target) {
                        return Err(CoreError::ConfigInvalid(format!(
                            "schedule task '{}' target storage '{target}' is not configured",
                            task.id
                        )));
                    }
                } else {
                    let (st_id, prefix_opt) = match target.split_once(':') {
                        Some((id, prefix)) => (id, Some(prefix)),
                        None => (target, None),
                    };
                    if st_id.trim().is_empty() {
                        return Err(CoreError::ConfigInvalid(format!(
                            "schedule task '{}' has empty storage ID in target '{target}'",
                            task.id
                        )));
                    }
                    if let Some(prefix) = prefix_opt {
                        if prefix.trim().is_empty()
                            || prefix.starts_with(['/', '\\'])
                            || prefix
                                .split(['/', '\\'])
                                .any(|seg| seg == "..")
                        {
                            return Err(CoreError::ConfigInvalid(format!(
                                "schedule task '{}' has invalid path prefix in target '{target}'",
                                task.id
                            )));
                        }
                    }
                    if !self.storages.is_empty() && !self.storages.iter().any(|s| s.id == st_id) {
                        return Err(CoreError::ConfigInvalid(format!(
                            "schedule task '{}' target storage '{st_id}' is not configured",
                            task.id
                        )));
                    }
                }
            }
            if let Some(to) = task.to.as_deref() {
                if op != "backup" {
                    return Err(CoreError::ConfigInvalid(format!(
                        "schedule task '{}' (op='{}') does not support 'to'",
                        task.id, task.op
                    )));
                }
                if to.trim().is_empty() || to.starts_with('-') {
                    return Err(CoreError::ConfigInvalid(format!(
                        "schedule task '{}' has invalid destination 'to' = '{to}'",
                        task.id
                    )));
                }
                if !self.storages.is_empty() {
                    let Some(dst) = self.storages.iter().find(|s| s.id == to) else {
                        return Err(CoreError::ConfigInvalid(format!(
                            "schedule task '{}' backup destination '{to}' is not configured",
                            task.id
                        )));
                    };
                    if dst.tier != StorageTier::Backup
                        || dst.backup_mode != BackupMode::Managed
                        || dst.access_mode != AccessMode::Managed
                        || dst.sealed
                    {
                        return Err(CoreError::ConfigInvalid(format!(
                            "schedule task '{}' backup destination '{to}' must be a writable, non-sealed tier='backup' managed backup storage",
                            task.id
                        )));
                    }
                }
            } else if op == "backup" {
                return Err(CoreError::ConfigInvalid(format!(
                    "schedule task '{}' (op='backup') requires an explicit writable 'to' backup storage ID",
                    task.id
                )));
            }
            if let Some(days) = task.older_than_days {
                if op != "verify" {
                    return Err(CoreError::ConfigInvalid(format!(
                        "schedule task '{}' (op='{}') does not support older_than_days",
                        task.id, task.op
                    )));
                }
                let valid = i64::try_from(days)
                    .ok()
                    .and_then(chrono::TimeDelta::try_days)
                    .and_then(|d| chrono::Utc::now().checked_sub_signed(d))
                    .and_then(|dt| dt.timestamp_nanos_opt())
                    .is_some();
                if !valid {
                    return Err(CoreError::ConfigInvalid(format!(
                        "schedule task '{}' older_than_days={days} is out of representable timestamp range",
                        task.id
                    )));
                }
            }
            if task.full && op != "scan" {
                return Err(CoreError::ConfigInvalid(format!(
                    "schedule task '{}' (op='{}') does not support full = true",
                    task.id, task.op
                )));
            }
        }
        Ok(())
    }

    pub fn normalized_extensions(&self) -> HashSet<String> {
        self.general
            .image_exts
            .iter()
            .chain(self.general.video_exts.iter())
            .chain(self.general.sidecar_exts.iter())
            .map(|e| {
                let lower = e.trim().to_ascii_lowercase();
                if lower.starts_with('.') {
                    lower
                } else {
                    format!(".{lower}")
                }
            })
            .collect()
    }
}

fn default_host_id() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "local-host".to_string())
        .to_ascii_lowercase()
}

fn default_host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "local-host".to_string())
}

fn default_db_path() -> PathBuf {
    PathBuf::from("./wing-photovault.db")
}

fn default_log_dir() -> PathBuf {
    PathBuf::from("./logs")
}

fn default_lang() -> String {
    "auto".to_string()
}

fn default_image_exts() -> Vec<String> {
    vec![
        ".jpg", ".jpeg", ".cr3", ".cr2", ".crw", ".dng", ".hif", ".heif", ".heic",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn default_video_exts() -> Vec<String> {
    vec![".mp4", ".mov", ".m4v", ".avi"]
        .into_iter()
        .map(String::from)
        .collect()
}

fn default_sidecar_exts() -> Vec<String> {
    vec![".xmp", ".thm"]
        .into_iter()
        .map(String::from)
        .collect()
}

fn default_true() -> bool {
    true
}

fn default_ssd_workers() -> usize {
    4
}

fn default_hdd_workers() -> usize {
    1
}

fn default_nas_workers() -> usize {
    2
}

fn default_db_batch_size() -> usize {
    1000
}

fn default_currency() -> String {
    "JPY".to_string()
}

#[cfg(test)]
mod tests;
