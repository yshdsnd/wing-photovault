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
