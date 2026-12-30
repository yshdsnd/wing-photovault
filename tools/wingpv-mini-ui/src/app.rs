use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::check_model::{CheckFetcher, StorageProbe};
use crate::config_model::ConfigDraft;
use crate::jobs_model::JobsMonitor;
use crate::runner::{
    build_simple_args, detect_wingpv_binary, with_background_flag, BackupParams, CommandRunner,
    FindParams, ImportParams, JournalParams, LinkDerivativesParams, PruneMissingParams,
    QuarantineParams, RecoverParams, ScanParams, StatsUiParams, VerifyParams,
};
use crate::setup_view::{render_setup_screen, SetupAction, SetupViewState};
use crate::ui_common::{render_two_step_controls, StepClick};
use crate::views;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveView {
    Home,
    Jobs,
    CardImport,
    Backup,
    FindExport,
    Organize,
    Setup,
    Expert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrganizeSection {
    DuplicatesQuarantine,
    LinkDerivatives,
    PruneMissing,
    NormalizeLenses,
    VerifyIntegrity,
    RecoverJournal,
}

pub(crate) struct WingUiApp {
    pub(crate) view: ActiveView,
    pub(crate) config_path: PathBuf,
    pub(crate) wingpv_bin: PathBuf,
    pub(crate) draft: ConfigDraft,
    /// Saved `(config_path, db_path)` last successfully loaded from or saved to disk.
    /// `None` when unsaved, invalid, or mid-switch.
    pub(crate) loaded_config: Option<(PathBuf, String)>,
    pub(crate) dirty: bool,
    pub(crate) status_banner: Option<(bool, String)>,
    pub(crate) show_paths_bar: bool,

    // Home dashboard (`wingpv check --format json`) & async storage reachability probe
    pub(crate) check_fetcher: CheckFetcher,
    pub(crate) storage_probe: StorageProbe,
    pub(crate) jobs_monitor: JobsMonitor,
    pub(crate) initial_check_triggered: bool,

    // Background launch toggles (`-b` / `--background` for real execution only)
    pub(crate) import_bg: bool,
    pub(crate) backup_bg: bool,
    pub(crate) verify_bg: bool,
    pub(crate) scan_bg: bool,

    // Two-step confirmation tracking (resets automatically whenever preview_key changes)
    pub(crate) confirmed_preview_key: Option<String>,
    pub(crate) preview_config: Option<(PathBuf, Vec<u8>)>,

    // Setup wizard & advanced config
    pub(crate) setup_state: SetupViewState,

    // Task: Card Import
    pub(crate) import_params: ImportParams,

    // Task: Backup
    pub(crate) backup_params: BackupParams,

    // Task: Find & Export
    pub(crate) find_params: FindParams,

    // Task: Organize / Maintenance
    pub(crate) organize_section: OrganizeSection,
    pub(crate) duplicates_storage: String,
    pub(crate) duplicates_include_backups: bool,
    pub(crate) quarantine_params: QuarantineParams,
    pub(crate) link_params: LinkDerivativesParams,
    pub(crate) prune_params: PruneMissingParams,
    pub(crate) verify_params: VerifyParams,
    pub(crate) recover_params: RecoverParams,

    // Expert tab (legacy raw CLI tools)
    pub(crate) query_json: bool,
    pub(crate) stats_params: StatsUiParams,
    pub(crate) scan_params: ScanParams,
    pub(crate) journal_params: JournalParams,
    pub(crate) export_storage_id: String,
    pub(crate) export_output_path: String,
    pub(crate) import_manifest_path: String,
    pub(crate) import_storage_override: String,

    pub(crate) runner: CommandRunner,
}

fn detect_default_config_path() -> PathBuf {
    let resolved = wing_photovault_core::platform::resolve_default_config_path(None);
    if resolved.is_file() {
        return resolved;
    }
    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(dir) = cur_exe.parent() {
            for ancestor in dir.ancestors().take(6) {
                let cand = ancestor.join("wing-photovault.toml");
                if cand.is_file() {
                    return cand;
                }
            }
        }
    }
    resolved
}

impl WingUiApp {
    pub(crate) fn new() -> Self {
        Self::with_config_path(detect_default_config_path())
    }

    pub(crate) fn with_config_path(default_cfg_path: PathBuf) -> Self {
        let (draft, loaded_config, banner, initial_view) = if default_cfg_path.is_file() {
            match fs::read_to_string(&default_cfg_path)
                .map_err(|e| e.to_string())
                .and_then(|s| ConfigDraft::from_toml_str(&s))
            {
                Ok(d) => {
                    let loaded = Some((default_cfg_path.clone(), d.db_path.clone()));
                    (
                        d,
                        loaded,
                        Some((true, format!("設定読み込み完了: {}", default_cfg_path.display()))),
                        ActiveView::Home,
                    )
                }
                Err(err) => (
                    ConfigDraft::default(),
                    None,
                    Some((false, format!("既存設定の読み込み失敗: {err}"))),
                    ActiveView::Setup,
                ),
            }
        } else {
            (
                ConfigDraft::default(),
                None,
                Some((
                    true,
                    "設定ファイルが見つかりません。ウィザードから初回設定を作成してください。"
                        .to_string(),
                )),
                ActiveView::Setup,
            )
        };

        Self {
            view: initial_view,
            config_path: default_cfg_path,
            wingpv_bin: detect_wingpv_binary(),
            draft,
            loaded_config,
            dirty: false,
            status_banner: banner,
            show_paths_bar: false,
            check_fetcher: CheckFetcher::default(),
            storage_probe: StorageProbe::default(),
            jobs_monitor: JobsMonitor::default(),
            initial_check_triggered: false,
            import_bg: false,
            backup_bg: false,
            verify_bg: false,
            scan_bg: false,
            confirmed_preview_key: None,
            preview_config: None,
            setup_state: SetupViewState::default(),
            import_params: ImportParams::default(),
            backup_params: BackupParams::default(),
            find_params: FindParams::default(),
            organize_section: OrganizeSection::DuplicatesQuarantine,
            duplicates_storage: String::new(),
            duplicates_include_backups: false,
            quarantine_params: QuarantineParams::default(),
            link_params: LinkDerivativesParams::default(),
            prune_params: PruneMissingParams::default(),
            verify_params: VerifyParams::default(),
            recover_params: RecoverParams::default(),
            query_json: false,
            stats_params: StatsUiParams::default(),
            scan_params: ScanParams::default(),
            journal_params: JournalParams::default(),
            export_storage_id: String::new(),
            export_output_path: "nas-manifest.jsonl".to_string(),
            import_manifest_path: String::new(),
            import_storage_override: String::new(),
            runner: CommandRunner::default(),
        }
    }

    pub(crate) fn probe_configured_storages(&self, ctx: &egui::Context, force_recheck: bool) {
        let roots: Vec<String> = self.draft.storages.iter().map(|s| s.root.clone()).collect();
        self.storage_probe
            .probe_roots(roots, force_recheck, ctx.clone());
    }

    pub(crate) fn invalidate_context(&mut self) {
        self.confirmed_preview_key = None;
        self.preview_config = None;
        self.check_fetcher.clear();
        self.jobs_monitor.clear();
        self.runner.clear();
    }

    /// Returns the unified `(wingpv_bin, config_path, db_path)` target backed by saved config.
    /// Returns `None` while the config is unsaved, missing, or mid-switch.
    pub(crate) fn active_saved_monitor_target(&self) -> Option<(PathBuf, PathBuf, String)> {
        if self.dirty || !self.config_path.is_file() {
            return None;
        }
        let (saved_cfg, saved_db) = self.loaded_config.as_ref()?;
        if saved_cfg != &self.config_path {
            return None;
        }
        Some((
            self.wingpv_bin.clone(),
            saved_cfg.clone(),
            saved_db.clone(),
        ))
    }

    pub(crate) fn sync_jobs_monitor(&self, ctx: &egui::Context) {
        if let Some((bin, cfg, db)) = self.active_saved_monitor_target() {
            self.jobs_monitor.configure(bin, cfg, db, ctx.clone());
        } else {
            self.jobs_monitor.clear();
        }
    }

    pub(crate) fn set_paths(&mut self, config: PathBuf, bin: PathBuf) {
        if self.runner.is_running() || (self.config_path == config && self.wingpv_bin == bin) {
            return;
        }
        if self.config_path != config {
            self.loaded_config = None;
        }
        self.invalidate_context();
        self.config_path = config;
        self.wingpv_bin = bin;
    }

    pub(crate) fn load_from_path(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.runner.is_running() {
            return;
        }
        self.invalidate_context();
        match fs::read_to_string(&path)
            .map_err(|e| format!("ファイル読み込みエラー: {e}"))
            .and_then(|s| ConfigDraft::from_toml_str(&s))
        {
            Ok(d) => {
                self.loaded_config = Some((path.clone(), d.db_path.clone()));
                self.config_path = path.clone();
                self.draft = d;
                self.dirty = false;
                self.status_banner = Some((true, format!("読み込みました: {}", path.display())));
                self.probe_configured_storages(ctx, true);
                self.refresh_dashboard(ctx);
            }
            Err(err) => {
                if self.config_path == path {
                    self.loaded_config = None;
                }
                self.status_banner = Some((false, err));
            }
        }
    }

    pub(crate) fn save_to_path(&mut self, path: PathBuf) -> bool {
        if self.runner.is_running() {
            return false;
        }
        self.invalidate_context();
        match self.draft.save_safely(&path) {
            Ok(bak) => {
                self.loaded_config = Some((path.clone(), self.draft.db_path.clone()));
                self.config_path = path.clone();
                self.dirty = false;
                let msg = match bak {
                    Some(b) => format!("保存しました: {}（退避: {}）", path.display(), b.display()),
                    None => format!("新規作成しました: {}", path.display()),
                };
                self.status_banner = Some((true, msg));
                true
            }
            Err(err) => {
                self.status_banner = Some((false, format!("保存中止: {err}")));
                false
            }
        }
    }

    pub(crate) fn refresh_dashboard(&mut self, ctx: &egui::Context) {
        self.check_fetcher.clear();
        if self.config_path.is_file() {
            self.check_fetcher
                .refresh(self.wingpv_bin.clone(), self.config_path.clone(), ctx.clone());
        } else {
            self.check_fetcher.clear();
        }
    }

    pub(crate) fn ensure_config_ready(&mut self) -> bool {
        if self.dirty || !self.config_path.is_file() {
            self.status_banner = Some((
                false,
                "設定ファイルが未保存または存在しません。先に「設定・ウィザード」で保存してください。"
                    .to_string(),
            ));
            return false;
        }
        true
    }

    pub(crate) fn run_cli(
        &mut self,
        ctx: &egui::Context,
        args: Vec<String>,
        preview_key: Option<String>,
    ) {
        if self.runner.is_running() || !self.ensure_config_ready() {
            return;
        }
        if preview_key.is_some() {
            self.preview_config = fs::read(&self.config_path)
                .ok()
                .map(|bytes| (self.wingpv_bin.clone(), bytes));
        } else {
            self.preview_config = None;
            // Clear confirmation after launching an actual mutating run
            self.confirmed_preview_key = None;
        }
        let work_dir = self
            .config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        self.runner
            .spawn(self.wingpv_bin.clone(), args, work_dir, preview_key, ctx.clone());
    }

    /// Launch a real (non-dry-run) command in background mode (`--background`) and refresh the
    /// live job monitor so the newly queued job appears immediately.
    pub(crate) fn run_cli_background(&mut self, ctx: &egui::Context, args: Vec<String>) {
        if self.runner.is_running() || !self.ensure_config_ready() {
            return;
        }
        let bg_args = with_background_flag(args);
        self.run_cli(ctx, bg_args, None);
        self.jobs_monitor.request_refresh();
    }

    pub(crate) fn is_preview_valid(&self, preview_key: &str) -> bool {
        self.runner.has_verified_preview(preview_key)
            && self.preview_config.as_ref().is_some_and(|(bin, bytes)| {
                bin == &self.wingpv_bin
                    && !self.dirty
                    && fs::read(&self.config_path).is_ok_and(|now| now == *bytes)
            })
    }

    /// Reusable 2-step "Preview (dry-run) -> Confirm -> Execute" safety panel.
    pub(crate) fn render_two_step_controls(
        &mut self,
        ui: &mut egui::Ui,
        preview_key: &str,
        can_preview: bool,
        preview_label: &str,
        execute_label: &str,
        confirm_label: &str,
    ) -> StepClick {
        let running = self.runner.is_running();
        let preview_ok = self.is_preview_valid(preview_key);
        render_two_step_controls(
            ui,
            running,
            preview_ok,
            &mut self.confirmed_preview_key,
            preview_key,
            can_preview,
            preview_label,
            execute_label,
            confirm_label,
        )
    }

    pub(crate) fn all_storage_ids(&self) -> Vec<String> {
        self.draft
            .storages
            .iter()
            .filter(|s| !s.id.trim().is_empty())
            .map(|s| s.id.clone())
            .collect()
    }

    fn render_setup_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let config_exists = self.config_path.is_file();
        let (changed, action) = render_setup_screen(
            ctx,
            ui,
            &mut self.setup_state,
            &mut self.draft,
            &self.storage_probe,
            config_exists,
            &mut self.status_banner,
        );
        if changed {
            self.dirty = true;
            self.probe_configured_storages(ctx, false);
        }
        match action {
            SetupAction::None => {}
            SetupAction::RecheckStorages => {
                self.probe_configured_storages(ctx, true);
            }
            SetupAction::Save => {
                let target = self.config_path.clone();
                if self.save_to_path(target) {
                    self.probe_configured_storages(ctx, true);
                    self.refresh_dashboard(ctx);
                }
            }
            SetupAction::SaveAndInit => {
                let target = self.config_path.clone();
                if self.save_to_path(target) {
                    self.probe_configured_storages(ctx, true);
                    let mut args = build_simple_args(&self.config_path, false, "db");
                    args.push("init".to_string());
                    self.view = ActiveView::Expert;
                    self.run_cli(ctx, args, None);
                }
            }
        }
    }
}

impl eframe::App for WingUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.initial_check_triggered {
            self.initial_check_triggered = true;
            self.probe_configured_storages(ctx, false);
            if self.config_path.is_file() {
                self.refresh_dashboard(ctx);
            }
        }
        self.sync_jobs_monitor(ctx);

        views::chrome::render_top_bar(self, ctx);
        views::chrome::render_sidebar(self, ctx);

        egui::CentralPanel::default().show(ctx, |ui| match self.view {
            ActiveView::Home => views::home::render_home_view(self, ctx, ui),
            ActiveView::Jobs => views::jobs::render_jobs_view(self, ctx, ui),
            ActiveView::CardImport => views::card_import::render_card_import_view(self, ctx, ui),
            ActiveView::Backup => views::backup::render_backup_view(self, ctx, ui),
            ActiveView::FindExport => views::find_export::render_find_export_view(self, ctx, ui),
            ActiveView::Organize => views::organize::render_organize_view(self, ctx, ui),
            ActiveView::Setup => self.render_setup_view(ctx, ui),
            ActiveView::Expert => views::expert::render_expert_view(self, ctx, ui),
        });
    }
}
