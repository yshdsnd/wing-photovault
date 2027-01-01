use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::check_model::{CheckFetcher, StorageProbe};
use crate::config_model::ConfigDraft;
use crate::jobs_model::JobsMonitor;
use crate::notifier;
use crate::runner::{
    build_simple_args, detect_wingpv_binary, with_background_flag, BackupParams, CommandRunner,
    FindParams, ImportParams, JournalParams, LinkDerivativesParams, PruneMissingParams,
    QuarantineParams, RecoverParams, ScanParams, StatsUiParams, VerifyParams,
};
use crate::setup_view::{render_setup_screen, SetupAction, SetupViewState};
use crate::tray::{self, TrayAction, TrayController};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoadedConfigSnapshot {
    pub(crate) path: PathBuf,
    pub(crate) db_path: String,
    pub(crate) raw_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MonitorTargetState {
    Ready {
        bin: PathBuf,
        config_path: PathBuf,
        db_path: String,
        config_bytes: Vec<u8>,
    },
    UnsavedOrSwitching,
    ExternalFileChanged,
}

pub(crate) struct WingUiApp {
    pub(crate) view: ActiveView,
    pub(crate) config_path: PathBuf,
    pub(crate) wingpv_bin: PathBuf,
    pub(crate) draft: ConfigDraft,
    /// Saved config snapshot last successfully loaded from or saved to disk.
    /// `None` when unsaved, invalid, or mid-switch.
    pub(crate) loaded_config: Option<LoadedConfigSnapshot>,
    pub(crate) dirty: bool,
    pub(crate) status_banner: Option<(bool, String)>,
    pub(crate) show_paths_bar: bool,

    // Home dashboard (`wingpv check --format json`) & async storage reachability probe
    pub(crate) check_fetcher: CheckFetcher,
    pub(crate) storage_probe: StorageProbe,
    pub(crate) jobs_monitor: JobsMonitor,
    pub(crate) initial_check_triggered: bool,

    // Phase 6-4b resident tray & OS native notification preferences
    pub(crate) tray: TrayController,
    pub(crate) notifier: notifier::NotificationDispatcher,
    pub(crate) notifications_enabled: bool,
    pub(crate) close_to_tray: bool,
    pub(crate) force_quit: bool,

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
            match fs::read(&default_cfg_path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    let text = std::str::from_utf8(&bytes)
                        .map_err(|e| format!("UTF-8 デコードエラー: {e}"))?;
                    let parsed = ConfigDraft::from_toml_str(text)?;
                    Ok((parsed, bytes))
                })
            {
                Ok((d, raw_bytes)) => {
                    let loaded = Some(LoadedConfigSnapshot {
                        path: default_cfg_path.clone(),
                        db_path: d.db_path.clone(),
                        raw_bytes,
                    });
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
            tray: TrayController::inactive(),
            notifier: notifier::NotificationDispatcher::new(),
            notifications_enabled: true,
            close_to_tray: false,
            force_quit: false,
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

    pub(crate) fn with_tray(mut self, tray: TrayController) -> Self {
        self.close_to_tray = tray.is_active();
        self.tray = tray;
        self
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

    /// Return the current monitor/control state purely from in-memory state (no disk I/O or
    /// `fs::canonicalize` on the UI thread). External config changes are detected off-thread
    /// by `JobsMonitor` (rate-limited) and re-verified strictly right before every operation.
    pub(crate) fn monitor_target_state(&self) -> MonitorTargetState {
        if self.dirty {
            return MonitorTargetState::UnsavedOrSwitching;
        }
        let Some(loaded) = self.loaded_config.as_ref() else {
            return MonitorTargetState::UnsavedOrSwitching;
        };
        if loaded.path != self.config_path {
            return MonitorTargetState::UnsavedOrSwitching;
        }
        if self.jobs_monitor.is_external_config_changed() {
            return MonitorTargetState::ExternalFileChanged;
        }
        MonitorTargetState::Ready {
            bin: self.wingpv_bin.clone(),
            config_path: loaded.path.clone(),
            db_path: loaded.db_path.clone(),
            config_bytes: loaded.raw_bytes.clone(),
        }
    }

    pub(crate) fn sync_jobs_monitor(&self, ctx: &egui::Context) {
        match self.monitor_target_state() {
            MonitorTargetState::Ready {
                bin,
                config_path,
                db_path,
                config_bytes,
            } => {
                self.jobs_monitor
                    .configure(bin, config_path, db_path, config_bytes, ctx.clone());
            }
            MonitorTargetState::UnsavedOrSwitching => {
                self.jobs_monitor.clear();
            }
            MonitorTargetState::ExternalFileChanged => {
                // Keep the disconnected + external_config_changed banner until user reloads,
                // saves, or switches configs (which calls invalidate_context -> clear()).
            }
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
        match fs::read(&path)
            .map_err(|e| format!("ファイル読み込みエラー: {e}"))
            .and_then(|bytes| {
                let text = std::str::from_utf8(&bytes)
                    .map_err(|e| format!("UTF-8 デコードエラー: {e}"))?;
                let parsed = ConfigDraft::from_toml_str(text)?;
                Ok((parsed, bytes))
            })
        {
            Ok((d, raw_bytes)) => {
                self.loaded_config = Some(LoadedConfigSnapshot {
                    path: path.clone(),
                    db_path: d.db_path.clone(),
                    raw_bytes,
                });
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
                self.loaded_config = fs::read(&path).ok().map(|raw_bytes| LoadedConfigSnapshot {
                    path: path.clone(),
                    db_path: self.draft.db_path.clone(),
                    raw_bytes,
                });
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
        for action in self.tray.drain_actions() {
            match action {
                TrayAction::ShowWindow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                TrayAction::OpenJobs => {
                    self.view = ActiveView::Jobs;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                TrayAction::QuitApp => {
                    self.force_quit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                }
            }
        }

        if ctx.input(|i| i.viewport().close_requested())
            && self.close_to_tray
            && self.tray.is_active()
            && !self.force_quit
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(tray::close_to_tray_command());
        }

        if !self.initial_check_triggered {
            self.initial_check_triggered = true;
            self.probe_configured_storages(ctx, false);
            if self.config_path.is_file() {
                self.refresh_dashboard(ctx);
            }
        }
        self.sync_jobs_monitor(ctx);
        let batch = self.jobs_monitor.drain_pending_notifications();
        self.notifier
            .enqueue_batch(batch, self.notifications_enabled);
        let tray_snap = self.jobs_monitor.snapshot();
        let tray_status = tray::compute_tray_status(
            &tray_snap.source,
            &tray_snap.jobs,
            tray_snap.error.as_deref(),
        );
        self.tray.update_status(&tray_status);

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
