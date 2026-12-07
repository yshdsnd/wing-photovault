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
    #[serde(default)]
    pub exclude_paths: Vec<PathBuf>,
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
mod tests {
    use super::*;

    #[test]
    fn rejects_external_backup_with_managed_access_mode() {
        let cfg = Config {
            host: HostConfig::default(),
            general: GeneralConfig::default(),
            scan: ScanConfig::default(),
            hash: HashConfig::default(),
            performance: PerformanceConfig::default(),
            exif: ExifConfig::default(),
            stats: StatsConfig::default(),
            trash: TrashConfig::default(),
            storages: vec![StorageConfig {
                id: "nas_ext".into(),
                root: PathBuf::from(r"\\eagle\photos"),
                media: MediaType::Nas,
                tier: StorageTier::Backup,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::External,
                failure_domain: Some("nas-eagle".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: None,
                io_workers: None,
                exclude_paths: vec![],
            }],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn enforces_read_only_and_backup_invariants() {
        let ext = StorageConfig {
            id: "nas_ext".into(),
            root: PathBuf::from(r"\\eagle\photos"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        assert!(!ext.allows_mutation());
        assert!(!ext.allows_duplicate_quarantine());

        let managed_backup = StorageConfig {
            id: "nas_mgr".into(),
            root: PathBuf::from(r"\\eagle\photos2"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        assert!(managed_backup.allows_mutation());
        assert!(!managed_backup.allows_duplicate_quarantine());
    }

    #[test]
    fn rejects_negative_gear_prices_in_stats_config() {
        let mut stats = StatsConfig::default();
        stats.lens_prices.insert("RF100-500mm".into(), -100.0);
        let cfg = Config {
            host: HostConfig::default(),
            general: GeneralConfig::default(),
            scan: ScanConfig::default(),
            hash: HashConfig::default(),
            performance: PerformanceConfig::default(),
            exif: ExifConfig::default(),
            stats,
            trash: TrashConfig::default(),
            storages: vec![],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_non_positive_crop_factor_in_stats_config() {
        let mut stats = StatsConfig::default();
        stats.camera_crop_factors.insert("Canon EOS R7".into(), 0.0);
        let cfg = Config {
            host: HostConfig::default(),
            general: GeneralConfig::default(),
            scan: ScanConfig::default(),
            hash: HashConfig::default(),
            performance: PerformanceConfig::default(),
            exif: ExifConfig::default(),
            stats,
            trash: TrashConfig::default(),
            storages: vec![],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn per_storage_io_workers_override_and_validation_works() {
        let perf = PerformanceConfig {
            nas_io_workers: 2,
            ..Default::default()
        };
        let eagle = StorageConfig {
            id: "nas_eagle".into(),
            root: PathBuf::from("/mnt/eagle"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::Managed,
            failure_domain: Some("nas-eagle".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: Some(6),
            exclude_paths: vec![],
        };
        let saturn = StorageConfig {
            id: "nas_saturn".into(),
            root: PathBuf::from("/mnt/saturn"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: Some("nas-saturn".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: Some(1),
            exclude_paths: vec![],
        };
        let default_nas = StorageConfig {
            id: "nas_default".into(),
            root: PathBuf::from("/mnt/other"),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: None,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: None,
            io_workers: None,
            exclude_paths: vec![],
        };
        assert_eq!(perf.workers_for_storage(&eagle), 6);
        assert_eq!(perf.workers_for_storage(&saturn), 1);
        assert_eq!(perf.workers_for_storage(&default_nas), 2);

        let mut bad = default_nas;
        bad.io_workers = Some(0);
        let cfg = Config {
            host: HostConfig::default(),
            general: GeneralConfig::default(),
            scan: ScanConfig::default(),
            hash: HashConfig::default(),
            performance: perf,
            exif: ExifConfig::default(),
            stats: StatsConfig::default(),
            trash: TrashConfig::default(),
            storages: vec![bad],
        };
        assert!(cfg.validate().is_err());
    }
}
