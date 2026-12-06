use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use wing_photovault_core::config::{
    Config, ExifBackend, ExifConfig, GeneralConfig, HashConfig, HostConfig, PerformanceConfig,
    ScanConfig, StatsConfig, StorageConfig,
};
use wing_photovault_core::config_edit::{
    render_config_preserving_comments, save_config_safely, suggest_failure_domain,
    suggest_storage_id, StoragePurpose,
};
use wing_photovault_core::model::{AccessMode, BackupMode, HashAlgorithm, MediaType, StorageTier};
use wing_photovault_core::platform::looks_like_network_path;

/// Editable storage row in the UI.
#[derive(Debug, Clone)]
pub struct StorageDraft {
    pub id: String,
    pub root: String,
    pub media: MediaType,
    pub tier: StorageTier,
    pub access_mode: AccessMode,
    pub backup_mode: BackupMode,
    pub failure_domain: String,
    pub backup_domain: Option<String>,
    pub sealed: bool,
    pub min_free_gb: Option<u64>,
    pub volume_id: String,
    pub priority_text: String,
    pub io_workers_text: String,
    /// One path per line in the UI.
    pub exclude_paths_text: String,
}

impl StorageDraft {
    pub fn new_managed(index: usize) -> Self {
        Self {
            id: format!("storage_{index}"),
            root: String::new(),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: String::new(),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: String::new(),
            priority_text: String::new(),
            io_workers_text: String::new(),
            exclude_paths_text: String::new(),
        }
    }

    pub fn new_external_nas(index: usize) -> Self {
        Self {
            id: format!("nas_backup_{index}"),
            root: r"\\eagle\photos".to_string(),
            media: MediaType::Nas,
            tier: StorageTier::Backup,
            access_mode: AccessMode::ReadOnly,
            backup_mode: BackupMode::External,
            failure_domain: "nas-eagle".to_string(),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: String::new(),
            priority_text: String::new(),
            io_workers_text: String::new(),
            exclude_paths_text: String::new(),
        }
    }

    /// Build a storage entry from the user-friendly wizard state.
    pub fn from_wizard(
        host_id: &str,
        wizard: &AddStorageWizard,
        existing_ids: &[String],
    ) -> Self {
        let root = Path::new(wizard.root.trim());
        let (tier, access_mode, backup_mode) = wizard.purpose.to_technical();
        let id = wizard.preview_id(existing_ids);
        let failure_domain = wizard.preview_domain(host_id);

        let mut draft = Self {
            id,
            root: root.to_string_lossy().into_owned(),
            media: wizard.media,
            tier,
            access_mode,
            backup_mode,
            failure_domain,
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: String::new(),
            priority_text: String::new(),
            io_workers_text: wizard.io_workers_text.trim().to_string(),
            exclude_paths_text: String::new(),
        };
        draft.enforce_invariants();
        draft
    }

    pub fn purpose(&self) -> StoragePurpose {
        StoragePurpose::from_storage(&self.to_config())
    }

    pub fn apply_purpose(&mut self, purpose: StoragePurpose) {
        let (tier, access_mode, backup_mode) = purpose.to_technical();
        self.tier = tier;
        self.access_mode = access_mode;
        self.backup_mode = backup_mode;
        self.enforce_invariants();
    }

    /// Enforce Fail Closed invariant in UI state: external backups are always read_only.
    pub fn enforce_invariants(&mut self) {
        if self.backup_mode == BackupMode::External {
            self.access_mode = AccessMode::ReadOnly;
        }
    }

    pub fn from_config(s: &StorageConfig) -> Self {
        let exclude_paths_text = s
            .exclude_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let mut draft = Self {
            id: s.id.clone(),
            root: s.root.to_string_lossy().into_owned(),
            media: s.media,
            tier: s.tier,
            access_mode: s.access_mode,
            backup_mode: s.backup_mode,
            failure_domain: s.failure_domain.clone().unwrap_or_default(),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: s.volume_id.clone().unwrap_or_default(),
            priority_text: s.priority.map(|p| p.to_string()).unwrap_or_default(),
            io_workers_text: s.io_workers.map(|w| w.to_string()).unwrap_or_default(),
            exclude_paths_text,
        };
        draft.enforce_invariants();
        draft
    }

    pub fn to_config(&self) -> StorageConfig {
        let exclude_paths = self
            .exclude_paths_text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect();
        let failure_domain = {
            let trimmed = self.failure_domain.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let volume_id = {
            let trimmed = self.volume_id.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let priority = self.priority_text.trim().parse::<i32>().ok();
        let io_workers = self.io_workers_text.trim().parse::<usize>().ok();
        let access_mode = if self.backup_mode == BackupMode::External {
            AccessMode::ReadOnly
        } else {
            self.access_mode
        };

        StorageConfig {
            id: self.id.trim().to_string(),
            root: PathBuf::from(self.root.trim()),
            media: self.media,
            tier: self.tier,
            access_mode,
            backup_mode: self.backup_mode,
            failure_domain,
            backup_domain: self.backup_domain.clone(),
            sealed: self.sealed,
            min_free_gb: self.min_free_gb,
            volume_id,
            priority,
            io_workers,
            exclude_paths,
        }
    }
}

/// Wizard state for adding a new storage step-by-step.
#[derive(Debug, Clone)]
pub struct AddStorageWizard {
    pub root: String,
    pub purpose: StoragePurpose,
    pub media: MediaType,
    pub custom_id: String,
    pub custom_domain: String,
    pub io_workers_text: String,
}

impl Default for AddStorageWizard {
    fn default() -> Self {
        Self {
            root: String::new(),
            purpose: StoragePurpose::WorkingHot,
            media: MediaType::Nvme,
            custom_id: String::new(),
            custom_domain: String::new(),
            io_workers_text: String::new(),
        }
    }
}

impl AddStorageWizard {
    pub fn set_root_and_infer_media(&mut self, path: &Path) {
        self.root = path.to_string_lossy().into_owned();
        if looks_like_network_path(path) {
            self.media = MediaType::Nas;
        }
    }

    pub fn preview_id(&self, existing_ids: &[String]) -> String {
        if !self.custom_id.trim().is_empty() {
            return self.custom_id.trim().to_string();
        }
        let p = Path::new(self.root.trim());
        suggest_storage_id(self.purpose, self.media, p, existing_ids)
    }

    pub fn preview_domain(&self, host_id: &str) -> String {
        if !self.custom_domain.trim().is_empty() {
            return self.custom_domain.trim().to_string();
        }
        let p = Path::new(self.root.trim());
        suggest_failure_domain(host_id, self.media, p)
    }
}

/// Editable lens alias row (`lens_model_raw` -> `lens_model`).
#[derive(Debug, Clone)]
pub struct LensAliasRow {
    pub raw: String,
    pub normalized: String,
}

/// Editable TOML configuration draft backed by `wing_photovault_core::config::Config`.
#[derive(Debug, Clone)]
pub struct ConfigDraft {
    /// Raw TOML text loaded from disk, kept so wizard saves preserve comments & untouched sections.
    pub source_toml: Option<String>,
    /// True when advanced sections outside `[host]`/`[general].db_path`/`lang`/`[[storages]]` were modified.
    pub advanced_sections_dirty: bool,
    pub host_id: String,
    pub host_name: String,
    pub db_path: String,
    pub log_dir: String,
    pub lang: String,
    pub image_exts_csv: String,
    pub video_exts_csv: String,
    pub sidecar_exts_csv: String,
    pub incremental: bool,
    pub follow_symlinks: bool,
    pub hash_algorithm: HashAlgorithm,
    pub partial_hash_enabled: bool,
    pub nvme_io_workers_text: String,
    pub ssd_io_workers: usize,
    pub hdd_io_workers: usize,
    pub nas_io_workers: usize,
    pub cpu_workers: usize,
    pub db_batch_size: usize,
    pub exif_backend: ExifBackend,
    pub exiftool_path: String,
    pub persistent_exiftool: bool,
    pub lens_aliases: Vec<LensAliasRow>,
    pub stats: StatsConfig,
    pub storages: Vec<StorageDraft>,
}

impl Default for ConfigDraft {
    fn default() -> Self {
        let cfg = Config {
            host: HostConfig::default(),
            general: GeneralConfig::default(),
            scan: ScanConfig::default(),
            hash: HashConfig::default(),
            performance: PerformanceConfig::default(),
            exif: ExifConfig::default(),
            stats: StatsConfig::default(),
            trash: Default::default(),
            storages: vec![],
        };
        Self::from_config(&cfg, None)
    }
}

impl ConfigDraft {
    pub fn from_config(cfg: &Config, source_toml: Option<String>) -> Self {
        let mut alias_pairs: Vec<(String, String)> = cfg
            .exif
            .lens_aliases
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        alias_pairs.sort_by(|a, b| a.0.cmp(&b.0));

        Self {
            source_toml,
            advanced_sections_dirty: false,
            host_id: cfg.host.id.clone(),
            host_name: cfg.host.name.clone(),
            db_path: cfg.general.db_path.to_string_lossy().into_owned(),
            log_dir: cfg.general.log_dir.to_string_lossy().into_owned(),
            lang: cfg.general.lang.clone(),
            image_exts_csv: cfg.general.image_exts.join(", "),
            video_exts_csv: cfg.general.video_exts.join(", "),
            sidecar_exts_csv: cfg.general.sidecar_exts.join(", "),
            incremental: cfg.scan.incremental,
            follow_symlinks: cfg.scan.follow_symlinks,
            hash_algorithm: cfg.hash.algorithm,
            partial_hash_enabled: cfg.hash.partial_hash_enabled,
            nvme_io_workers_text: cfg
                .performance
                .nvme_io_workers
                .map(|w| w.to_string())
                .unwrap_or_default(),
            ssd_io_workers: cfg.performance.ssd_io_workers,
            hdd_io_workers: cfg.performance.hdd_io_workers,
            nas_io_workers: cfg.performance.nas_io_workers,
            cpu_workers: cfg.performance.cpu_workers,
            db_batch_size: cfg.performance.db_batch_size,
            exif_backend: cfg.exif.backend,
            exiftool_path: cfg.exif.exiftool_path.clone(),
            persistent_exiftool: cfg.exif.persistent_exiftool,
            lens_aliases: alias_pairs
                .into_iter()
                .map(|(raw, normalized)| LensAliasRow { raw, normalized })
                .collect(),
            stats: cfg.stats.clone(),
            storages: cfg.storages.iter().map(StorageDraft::from_config).collect(),
        }
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, String> {
        let cfg: Config = toml::from_str(raw).map_err(|e| format!("TOML 解析エラー: {e}"))?;
        cfg.validate()
            .map_err(|e| format!("設定検証エラー: {e}"))?;
        Ok(Self::from_config(&cfg, Some(raw.to_string())))
    }

    pub fn to_config(&self) -> Config {
        let parse_csv = |s: &str| -> Vec<String> {
            s.split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(String::from)
                .collect()
        };

        let mut lens_aliases = HashMap::new();
        for row in &self.lens_aliases {
            let k = row.raw.trim();
            let v = row.normalized.trim();
            if !k.is_empty() && !v.is_empty() {
                lens_aliases.insert(k.to_string(), v.to_string());
            }
        }

        let nvme_io_workers = self.nvme_io_workers_text.trim().parse::<usize>().ok();

        Config {
            host: HostConfig {
                id: self.host_id.trim().to_string(),
                name: self.host_name.trim().to_string(),
            },
            general: GeneralConfig {
                db_path: PathBuf::from(self.db_path.trim()),
                log_dir: PathBuf::from(self.log_dir.trim()),
                lang: if self.lang.trim().is_empty() {
                    "auto".to_string()
                } else {
                    self.lang.trim().to_string()
                },
                image_exts: parse_csv(&self.image_exts_csv),
                video_exts: parse_csv(&self.video_exts_csv),
                sidecar_exts: parse_csv(&self.sidecar_exts_csv),
            },
            scan: ScanConfig {
                incremental: self.incremental,
                follow_symlinks: self.follow_symlinks,
            },
            hash: HashConfig {
                algorithm: self.hash_algorithm,
                partial_hash_enabled: self.partial_hash_enabled,
            },
            performance: PerformanceConfig {
                nvme_io_workers,
                ssd_io_workers: self.ssd_io_workers.max(1),
                hdd_io_workers: self.hdd_io_workers.max(1),
                nas_io_workers: self.nas_io_workers.max(1),
                cpu_workers: self.cpu_workers,
                db_batch_size: self.db_batch_size.max(1),
            },
            exif: ExifConfig {
                backend: self.exif_backend,
                exiftool_path: self.exiftool_path.trim().to_string(),
                persistent_exiftool: self.persistent_exiftool,
                lens_aliases,
            },
            stats: self.stats.clone(),
            trash: Default::default(),
            storages: self.storages.iter().map(StorageDraft::to_config).collect(),
        }
    }

    /// Validate against Core Fail Closed rules plus UI-level completeness checks.
    pub fn validate(&self) -> Result<(), String> {
        let cfg = self.to_config();
        cfg.validate().map_err(|e| e.to_string())?;
        if cfg.general.db_path.as_os_str().is_empty() {
            return Err("general.db_path を空にはできません".to_string());
        }
        for s in &cfg.storages {
            if s.root.as_os_str().is_empty() {
                return Err(format!("ストレージ '{}' のルートパスが空です", s.id));
            }
        }
        // Check duplicate non-empty lens alias keys
        let mut seen = std::collections::HashSet::new();
        for row in &self.lens_aliases {
            let k = row.raw.trim();
            let v = row.normalized.trim();
            if k.is_empty() && v.is_empty() {
                continue;
            }
            if k.is_empty() || v.is_empty() {
                return Err("lens_aliases は元の名前と正規化後の両方を入力してください".to_string());
            }
            if !seen.insert(k) {
                return Err(format!("lens_aliases のキーが重複しています: '{k}'"));
            }
        }
        Ok(())
    }

    /// Render TOML text for preview or saving.
    /// Uses `config_edit::render_config_preserving_comments` when only wizard-managed sections
    /// (`[host]`, `[general].db_path`/`lang`, `[[storages]]`) were edited.
    pub fn to_toml_string(&self) -> Result<String, String> {
        self.validate()?;
        let cfg = self.to_config();
        if !self.advanced_sections_dirty {
            render_config_preserving_comments(self.source_toml.as_deref(), &cfg)
                .map_err(|e| format!("TOML 生成エラー: {e}"))
        } else {
            let rendered = toml::to_string_pretty(&cfg)
                .map_err(|e| format!("TOML シリアライズ失敗: {e}"))?;
            let reparsed: Config =
                toml::from_str(&rendered).map_err(|e| format!("ラウンドトリップ解析失敗: {e}"))?;
            reparsed
                .validate()
                .map_err(|e| format!("ラウンドトリップ検証失敗: {e}"))?;
            Ok(rendered)
        }
    }

    /// Safely save to `path` with `.bak` backup and reload verification (Fail Closed).
    /// Returns `Ok((saved_toml, Option<backup_path>))`.
    pub fn save_safely(&mut self, path: &Path) -> Result<Option<PathBuf>, String> {
        self.validate()?;
        let cfg = self.to_config();

        if !self.advanced_sections_dirty {
            let bak = save_config_safely(path, self.source_toml.as_deref(), &cfg)
                .map_err(|e| format!("安全保存エラー: {e}"))?;
            if let Ok(reloaded_raw) = fs::read_to_string(path) {
                self.source_toml = Some(reloaded_raw);
            }
            return Ok(bak);
        }

        // Full save path (when advanced sections like lens_aliases or performance were modified)
        let rendered = self.to_toml_string()?;
        let backup_path = if path.exists() {
            let mut bak = path.as_os_str().to_os_string();
            bak.push(".bak");
            let bak_path = PathBuf::from(bak);
            fs::copy(path, &bak_path).map_err(|e| format!("バックアップ作成失敗: {e}"))?;
            Some(bak_path)
        } else {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("ディレクトリ作成失敗: {e}"))?;
                }
            }
            None
        };

        if let Err(err) = fs::write(path, rendered.as_bytes()) {
            if let Some(bak) = &backup_path {
                let _ = fs::copy(bak, path);
            }
            return Err(format!("書き込み失敗: {err}"));
        }

        if let Err(err) = Config::load(path) {
            if let Some(bak) = &backup_path {
                let _ = fs::copy(bak, path);
            }
            return Err(format!("保存後の再検証に失敗したためロールバックしました: {err}"));
        }

        self.source_toml = Some(rendered);
        self.advanced_sections_dirty = false;
        Ok(backup_path)
    }

    /// Append a sample set of legacy lens aliases without overwriting existing keys.
    pub fn add_sample_lens_aliases(&mut self) {
        let samples = [
            ("Unknown 100-400mm", "EF100-400mm f/4.5-5.6L IS USM"),
            ("Unknown 10-22mm", "EF-S10-22mm f/3.5-4.5 USM"),
            ("Unknown 17-85mm", "EF-S17-85mm f/4-5.6 IS USM"),
            ("Unknown 28-75mm", "TAMRON SP AF 28-75mm F/2.8 XR Di"),
            ("28-75mm", "TAMRON SP AF 28-75mm F/2.8 XR Di"),
            ("Unknown 90mm", "TAMRON SP AF90mm F/2.8 Di MACRO 1:1"),
            ("15-30mm", "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL"),
            ("Unknown 50mm", "EF50mm f/1.8 II"),
        ];
        for (k, v) in samples {
            if !self.lens_aliases.iter().any(|r| r.raw.trim() == k) {
                self.lens_aliases.push(LensAliasRow {
                    raw: k.to_string(),
                    normalized: v.to_string(),
                });
                self.advanced_sections_dirty = true;
            }
        }
    }

    pub fn existing_storage_ids(&self) -> Vec<String> {
        self.storages.iter().map(|s| s.id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_windows_paths_and_enforces_external_backup_read_only() {
        let mut draft = ConfigDraft {
            host_id: "main-pc".into(),
            host_name: "Main Windows PC".into(),
            db_path: r"C:\Users\yoshi\wing-photovault.db".into(),
            ..Default::default()
        };

        let mut nas = StorageDraft::new_external_nas(1);
        nas.access_mode = AccessMode::Managed; // Should be forced back to ReadOnly
        nas.enforce_invariants();
        assert_eq!(nas.access_mode, AccessMode::ReadOnly);

        let mut ssd = StorageDraft::new_managed(1);
        ssd.id = "ssd_hot_g".into();
        ssd.root = r"G:\Photos".into();
        ssd.media = MediaType::Nvme;
        ssd.exclude_paths_text = "G:\\Photos\\_Showcase\n".into();

        draft.storages = vec![ssd, nas];
        draft.add_sample_lens_aliases();

        let toml_text = draft.to_toml_string().unwrap();
        let reloaded = ConfigDraft::from_toml_str(&toml_text).unwrap();

        assert_eq!(reloaded.storages.len(), 2);
        assert_eq!(reloaded.storages[0].root, r"G:\Photos");
        assert_eq!(reloaded.storages[1].root, r"\\eagle\photos");
        assert_eq!(reloaded.storages[1].access_mode, AccessMode::ReadOnly);
        assert_eq!(reloaded.lens_aliases.len(), 8);
    }

    #[test]
    fn wizard_save_preserves_comments_and_lens_aliases() {
        let original = r#"# ユーザー独自コメント
[host]
id = "ikaros"
name = "Ikaros"

[general]
db_path = "./wing-photovault.db"
lang = "ja"

[exif.lens_aliases]
# 大事なレンズ辞書コメント
"Unknown 100-400mm" = "EF100-400mm f/4.5-5.6L IS USM"

[[storages]]
id = "ssd_hot_j"
root = 'J:\Pictures'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
"#;
        let mut draft = ConfigDraft::from_toml_str(original).unwrap();
        let mut wiz = AddStorageWizard {
            purpose: StoragePurpose::ManagedBackup,
            io_workers_text: "4".into(),
            ..Default::default()
        };
        wiz.set_root_and_infer_media(Path::new(r"\\eagle.local\yoshi\Pictures"));
        assert_eq!(wiz.media, MediaType::Nas);
        let added = StorageDraft::from_wizard(&draft.host_id, &wiz, &draft.existing_storage_ids());
        assert_eq!(added.id, "nas_backup_eagle");
        assert_eq!(added.access_mode, AccessMode::Managed);
        assert_eq!(added.backup_mode, BackupMode::Managed);
        draft.storages.push(added);

        let dir = std::env::temp_dir().join(format!(
            "wingpv_ui_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let cfg_path = dir.join("wing-photovault.toml");
        fs::write(&cfg_path, original).unwrap();

        let bak = draft.save_safely(&cfg_path).unwrap();
        assert!(bak.is_some());
        let saved = fs::read_to_string(&cfg_path).unwrap();
        assert!(saved.contains("# ユーザー独自コメント"));
        assert!(saved.contains("# 大事なレンズ辞書コメント"));
        assert!(saved.contains("Unknown 100-400mm"));
        assert!(saved.contains("nas_backup_eagle"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_duplicate_storage_ids_and_empty_roots() {
        let mut draft = ConfigDraft {
            storages: vec![StorageDraft::new_managed(1)],
            ..Default::default()
        };
        assert!(draft.validate().is_err()); // empty root

        draft.storages[0].root = r"F:\Photos".into();
        let mut dup = draft.storages[0].clone();
        dup.root = r"G:\Photos".into();
        draft.storages.push(dup);
        assert!(draft.validate().is_err()); // duplicate storage id
    }
}
