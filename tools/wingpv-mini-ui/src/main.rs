#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

const CLI_PROTOCOL_ARG: &str = "--mini-ui-protocol=1";

mod check_model;
mod config_model;
mod runner;
mod setup_view;

use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui;
use wing_photovault_core::model::{AccessMode, BackupMode, StorageTier};

use crate::check_model::{human_bytes, CheckFetcher, CheckReport, StorageProbe};
use crate::config_model::ConfigDraft;
use crate::runner::{
    build_backup_args, build_duplicates_args, build_export_manifest_args, build_find_args,
    build_import_args, build_import_manifest_args, build_journal_args,
    build_link_derivatives_args, build_normalize_lenses_args, build_prune_missing_args,
    build_quarantine_duplicates_args, build_quarantine_list_args, build_recover_args,
    build_restore_args, build_scan_args, build_simple_args, build_stats_args, build_verify_args,
    detect_wingpv_binary, BackupParams, CommandRunner, FindParams, ImportParams, JournalParams,
    LinkDerivativesParams, PruneMissingParams, QuarantineParams, RecoverParams, ScanParams,
    StatsCategoryUi, StatsUiParams, VerifyParams,
};
use crate::setup_view::{render_setup_screen, SetupAction, SetupViewState};

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("WING PhotoVault")
            .with_inner_size([1200.0, 820.0])
            .with_min_inner_size([920.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "WING PhotoVault",
        options,
        Box::new(|cc| {
            configure_japanese_fonts(&cc.egui_ctx);
            Ok(Box::new(WingUiApp::new()))
        }),
    )
}

fn configure_japanese_fonts(ctx: &egui::Context) {
    let proportional_candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\YuGothM.ttc",
            r"C:\Windows\Fonts\meiryo.ttc",
            r"C:\Windows\Fonts\YuGothR.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/local/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        ]
    };

    let monospace_candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\BIZ-UDGothicR.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
            r"C:\Windows\Fonts\meiryo.ttc",
            r"C:\Windows\Fonts\YuGothM.ttc",
        ]
    } else {
        proportional_candidates
    };

    let mut fonts = egui::FontDefinitions::default();
    let mut loaded_any = false;

    for path in proportional_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts.font_data.insert(
                "jp_proportional".to_owned(),
                egui::FontData::from_owned(bytes),
            );
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "jp_proportional".to_owned());
            }
            loaded_any = true;
            break;
        }
    }

    for path in monospace_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts.font_data.insert(
                "jp_monospace".to_owned(),
                egui::FontData::from_owned(bytes),
            );
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                family.insert(0, "jp_monospace".to_owned());
            }
            loaded_any = true;
            break;
        }
    }

    if loaded_any {
        ctx.set_fonts(fonts);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Home,
    CardImport,
    Backup,
    FindExport,
    Organize,
    Setup,
    Expert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrganizeSection {
    DuplicatesQuarantine,
    LinkDerivatives,
    PruneMissing,
    NormalizeLenses,
    VerifyIntegrity,
    RecoverJournal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepClick {
    None,
    Preview,
    Execute,
}

struct WingUiApp {
    view: ActiveView,
    config_path: PathBuf,
    wingpv_bin: PathBuf,
    draft: ConfigDraft,
    dirty: bool,
    status_banner: Option<(bool, String)>,
    show_paths_bar: bool,

    // Home dashboard (`wingpv check --format json`) & async storage reachability probe
    check_fetcher: CheckFetcher,
    storage_probe: StorageProbe,
    initial_check_triggered: bool,

    // Two-step confirmation tracking (resets automatically whenever preview_key changes)
    confirmed_preview_key: Option<String>,
    preview_config: Option<(PathBuf, Vec<u8>)>,

    // Setup wizard & advanced config
    setup_state: SetupViewState,

    // Task: Card Import
    import_params: ImportParams,

    // Task: Backup
    backup_params: BackupParams,

    // Task: Find & Export
    find_params: FindParams,

    // Task: Organize / Maintenance
    organize_section: OrganizeSection,
    duplicates_storage: String,
    duplicates_include_backups: bool,
    quarantine_params: QuarantineParams,
    link_params: LinkDerivativesParams,
    prune_params: PruneMissingParams,
    verify_params: VerifyParams,
    recover_params: RecoverParams,

    // Expert tab (legacy raw CLI tools)
    query_json: bool,
    stats_params: StatsUiParams,
    scan_params: ScanParams,
    journal_params: JournalParams,
    export_storage_id: String,
    export_output_path: String,
    import_manifest_path: String,
    import_storage_override: String,

    runner: CommandRunner,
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
    fn new() -> Self {
        Self::with_config_path(detect_default_config_path())
    }

    fn with_config_path(default_cfg_path: PathBuf) -> Self {
        let (draft, banner, initial_view) = if default_cfg_path.is_file() {
            match fs::read_to_string(&default_cfg_path)
                .map_err(|e| e.to_string())
                .and_then(|s| ConfigDraft::from_toml_str(&s))
            {
                Ok(d) => (
                    d,
                    Some((true, format!("設定読み込み完了: {}", default_cfg_path.display()))),
                    ActiveView::Home,
                ),
                Err(err) => (
                    ConfigDraft::default(),
                    Some((false, format!("既存設定の読み込み失敗: {err}"))),
                    ActiveView::Setup,
                ),
            }
        } else {
            (
                ConfigDraft::default(),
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
            dirty: false,
            status_banner: banner,
            show_paths_bar: false,
            check_fetcher: CheckFetcher::default(),
            storage_probe: StorageProbe::default(),
            initial_check_triggered: false,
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

    fn probe_configured_storages(&self, ctx: &egui::Context, force_recheck: bool) {
        let roots: Vec<String> = self.draft.storages.iter().map(|s| s.root.clone()).collect();
        self.storage_probe
            .probe_roots(roots, force_recheck, ctx.clone());
    }

    fn invalidate_context(&mut self) {
        self.confirmed_preview_key = None;
        self.preview_config = None;
        self.check_fetcher.clear();
        self.runner.clear();
    }

    fn set_paths(&mut self, config: PathBuf, bin: PathBuf) {
        if self.runner.is_running() || (self.config_path == config && self.wingpv_bin == bin) {
            return;
        }
        self.invalidate_context();
        self.config_path = config;
        self.wingpv_bin = bin;
    }

    fn load_from_path(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.runner.is_running() { return; }
        self.invalidate_context();
        match fs::read_to_string(&path)
            .map_err(|e| format!("ファイル読み込みエラー: {e}"))
            .and_then(|s| ConfigDraft::from_toml_str(&s))
        {
            Ok(d) => {
                self.config_path = path.clone();
                self.draft = d;
                self.dirty = false;
                self.status_banner = Some((true, format!("読み込みました: {}", path.display())));
                self.probe_configured_storages(ctx, true);
                self.refresh_dashboard(ctx);
            }
            Err(err) => {
                self.status_banner = Some((false, err));
            }
        }
    }

    fn save_to_path(&mut self, path: PathBuf) -> bool {
        if self.runner.is_running() { return false; }
        self.invalidate_context();
        match self.draft.save_safely(&path) {
            Ok(bak) => {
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

    fn refresh_dashboard(&mut self, ctx: &egui::Context) {
        self.check_fetcher.clear();
        if self.config_path.is_file() {
            self.check_fetcher
                .refresh(self.wingpv_bin.clone(), self.config_path.clone(), ctx.clone());
        } else {
            self.check_fetcher.clear();
        }
    }

    fn ensure_config_ready(&mut self) -> bool {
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

    fn run_cli(&mut self, ctx: &egui::Context, args: Vec<String>, preview_key: Option<String>) {
        if self.runner.is_running() || !self.ensure_config_ready() {
            return;
        }
        if preview_key.is_some() {
            self.preview_config = std::fs::read(&self.config_path).ok().map(|bytes| (self.wingpv_bin.clone(), bytes));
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

    /// Reusable 2-step "Preview (dry-run) -> Confirm -> Execute" safety panel.
    fn render_two_step_controls(
        &mut self,
        ui: &mut egui::Ui,
        preview_key: &str,
        can_preview: bool,
        preview_label: &str,
        execute_label: &str,
        confirm_label: &str,
    ) -> StepClick {
        let running = self.runner.is_running();
        let preview_ok = self.runner.has_verified_preview(preview_key)
            && self.preview_config.as_ref().is_some_and(|(bin, bytes)| {
                bin == &self.wingpv_bin && !self.dirty && std::fs::read(&self.config_path).is_ok_and(|now| now == *bytes)
            });
        let mut clicked = StepClick::None;

        // If preview is no longer valid for current parameters, reset checkbox automatically
        if !preview_ok && self.confirmed_preview_key.as_deref() == Some(preview_key) {
            self.confirmed_preview_key = None;
        }

        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!running && can_preview, |ui| {
                if ui.button(preview_label).clicked() {
                    self.confirmed_preview_key = None;
                    clicked = StepClick::Preview;
                }
            });

            ui.separator();

            if preview_ok {
                let mut checked = self.confirmed_preview_key.as_deref() == Some(preview_key);
                if ui.checkbox(&mut checked, confirm_label).changed() {
                    self.confirmed_preview_key = if checked {
                        Some(preview_key.to_string())
                    } else {
                        None
                    };
                }
                ui.add_enabled_ui(!running && checked, |ui| {
                    let btn = egui::Button::new(
                        egui::RichText::new(execute_label).strong(),
                    )
                    .fill(if checked {
                        egui::Color32::from_rgb(35, 125, 75)
                    } else {
                        ui.visuals().widgets.inactive.weak_bg_fill
                    });
                    if ui.add(btn).clicked() {
                        clicked = StepClick::Execute;
                    }
                });
            } else {
                ui.colored_label(
                    egui::Color32::from_rgb(160, 140, 80),
                    "→ 先に「1. プレビュー」を実行して内容を確認すると、本番実行が有効になります。",
                );
            }
        });

        clicked
    }

    fn all_storage_ids(&self) -> Vec<String> {
        self.draft
            .storages
            .iter()
            .filter(|s| !s.id.trim().is_empty())
            .map(|s| s.id.clone())
            .collect()
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.label("設定:");
                ui.strong(self.config_path.display().to_string());
                if self.dirty {
                    ui.colored_label(egui::Color32::from_rgb(220, 140, 40), "（未保存）");
                }

                if ui.small_button("開く...").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("TOML Config", &["toml"])
                        .pick_file()
                    {
                        self.load_from_path(p, ctx);
                    }
                }
                if self.dirty && ui.small_button("保存").clicked() {
                    let target = self.config_path.clone();
                    if self.save_to_path(target) {
                        self.refresh_dashboard(ctx);
                    }
                }
                if ui.small_button("別名保存...").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("TOML Config", &["toml"])
                        .set_file_name("wing-photovault.toml")
                        .save_file()
                    {
                        if self.save_to_path(p) {
                            self.refresh_dashboard(ctx);
                        }
                    }
                }

                ui.separator();
                let paths_btn = if self.show_paths_bar {
                    "パス設定を隠す"
                } else {
                    "パス / バイナリ設定"
                };
                if ui.small_button(paths_btn).clicked() {
                    self.show_paths_bar = !self.show_paths_bar;
                }

                if let Some((ok, msg)) = &self.status_banner {
                    ui.separator();
                    let color = if *ok {
                        egui::Color32::from_rgb(70, 150, 220)
                    } else {
                        egui::Color32::from_rgb(215, 70, 70)
                    };
                    ui.colored_label(color, msg);
                }
            });

            if self.show_paths_bar {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!self.runner.is_running(), |ui| {
                        ui.label("設定ファイル:");
                        let mut cfg_str = self.config_path.to_string_lossy().into_owned();
                        if ui
                            .add(egui::TextEdit::singleline(&mut cfg_str).desired_width(280.0))
                            .changed()
                        {
                            self.set_paths(PathBuf::from(cfg_str), self.wingpv_bin.clone());
                        }
                        ui.label("wingpv バイナリ:");
                        let mut bin_str = self.wingpv_bin.to_string_lossy().into_owned();
                        if ui
                            .add(egui::TextEdit::singleline(&mut bin_str).desired_width(280.0))
                            .changed()
                        {
                            self.set_paths(self.config_path.clone(), PathBuf::from(bin_str));
                        }
                        if ui.small_button("選択...").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_file() {
                                self.set_paths(self.config_path.clone(), p);
                            }
                        }
                        if ui.small_button("自動検出").clicked() {
                            self.set_paths(self.config_path.clone(), detect_wingpv_binary());
                        }
                    });
                });
            }
            ui.add_space(2.0);
        });
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("nav_sidebar")
            .resizable(false)
            .exact_width(196.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.heading("WING PhotoVault");
                ui.small(format!("v{}", env!("WINGPV_BUILD_VERSION")));
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                let nav_items: &[(ActiveView, &str, &str)] = &[
                    (ActiveView::Home, "ホーム", "状態・バックアップ率"),
                    (ActiveView::CardImport, "カード取り込み", "SD / CFexpress 取り込み"),
                    (ActiveView::Backup, "バックアップ", "NAS 等へ安全同期"),
                    (ActiveView::FindExport, "検索・書き出し", "条件検索とコピー"),
                    (ActiveView::Organize, "整理・保守", "重複・派生物・missing"),
                ];

                for &(target, title, desc) in nav_items {
                    let selected = self.view == target;
                    let resp = ui.add_sized(
                        [180.0, 42.0],
                        egui::SelectableLabel::new(
                            selected,
                            format!("{title}\n  {desc}"),
                        ),
                    );
                    if resp.clicked() {
                        self.view = target;
                    }
                    ui.add_space(2.0);
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                for &(target, title, desc) in &[
                    (ActiveView::Setup, "設定・ウィザード", "ドライブ追加・.toml"),
                    (ActiveView::Expert, "上級者向け", "scan / stats / manifest"),
                ] {
                    let selected = self.view == target;
                    let resp = ui.add_sized(
                        [180.0, 40.0],
                        egui::SelectableLabel::new(selected, format!("{title}\n  {desc}")),
                    );
                    if resp.clicked() {
                        self.view = target;
                    }
                    ui.add_space(2.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(6.0);
                    match self.draft.validate() {
                        Ok(()) => {
                            ui.colored_label(
                                egui::Color32::from_rgb(40, 160, 80),
                                format!("● 設定 OK ({} ストレージ)", self.draft.storages.len()),
                            );
                        }
                        Err(_) => {
                            ui.colored_label(
                                egui::Color32::from_rgb(210, 70, 70),
                                "● 設定にエラーあり",
                            );
                        }
                    }
                    if self.runner.is_running() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.small("タスク実行中...");
                        });
                    }
                });
            });
    }

    fn render_home_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let running = self.runner.is_running();
        let snap = self.check_fetcher.snapshot();

        ui.horizontal(|ui| {
            ui.heading("ホーム（ライブラリ状況）");
            ui.separator();
            ui.add_enabled_ui(!snap.loading && self.config_path.is_file(), |ui| {
                if ui.button("最新の状態に更新 (check)").clicked() {
                    self.refresh_dashboard(ctx);
                }
            });
            ui.add_enabled_ui(!running && self.config_path.is_file(), |ui| {
                if ui.button("差分スキャン実行 (scan)").clicked() {
                    let args = build_simple_args(&self.config_path, false, "scan");
                    self.view = ActiveView::Expert;
                    self.run_cli(ctx, args, None);
                }
            });
            if snap.loading {
                ui.spinner();
                ui.small("チェック中...");
            }
        });
        ui.add_space(6.0);

        if !self.config_path.is_file() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.heading("はじめに: 写真フォルダを登録しましょう");
                ui.label("設定ファイル（wing-photovault.toml）がまだ作成されていません。設定ウィザードで写真フォルダとバックアップ先を登録してください。");
                ui.add_space(6.0);
                if ui.button("設定ウィザードを開く →").clicked() {
                    self.view = ActiveView::Setup;
                }
            });
            return;
        }

        if let Some(err) = &snap.error {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.colored_label(
                    egui::Color32::from_rgb(215, 80, 80),
                    "ライブラリ状態の取得に失敗しました",
                );
                ui.monospace(err);
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("設定ウィザードで DB を初期化 (init)").clicked() {
                        self.view = ActiveView::Setup;
                    }
                    if ui.button("再試行").clicked() {
                        self.refresh_dashboard(ctx);
                    }
                });
            });
            return;
        }

        let Some(report) = snap.report else {
            ui.label("「最新の状態に更新 (check)」を押すと、バックアップ達成率やストレージ一覧を表示します。");
            return;
        };

        let mut pending_rec: Option<String> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            self.render_dashboard_cards(ui, &report);
            ui.add_space(10.0);

            // Recommendations
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.strong("おすすめの次の操作");
                ui.add_space(4.0);
                for rec in &report.recommendations {
                    ui.horizontal(|ui| {
                        if ui.button(format!("実行 / 開く: {}", rec.command)).clicked() {
                            pending_rec = Some(rec.command.clone());
                        }
                        ui.label(&rec.reason);
                    });
                }
            });

            ui.add_space(10.0);

            // Storages table
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.strong(format!("ストレージ一覧 ({} 件)", report.storages.len()));
                ui.add_space(4.0);
                egui::Grid::new("home_storages_grid")
                    .striped(true)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("状態");
                        ui.strong("ストレージ ID");
                        ui.strong("種別");
                        ui.strong("権限 / 役割");
                        ui.strong("ファイル数");
                        ui.strong("容量");
                        ui.strong("missing");
                        ui.strong("ルートパス");
                        ui.end_row();

                        for st in &report.storages {
                            if st.online {
                                ui.colored_label(
                                    egui::Color32::from_rgb(40, 165, 85),
                                    "● 接続中",
                                );
                            } else {
                                ui.colored_label(
                                    egui::Color32::from_rgb(180, 140, 50),
                                    "○ 未接続",
                                );
                            }
                            ui.strong(&st.storage_id);
                            ui.label(format!("{} / {}", st.tier, st.media_type));
                            let role_label = if st.backup_mode == "external" {
                                "外部バックアップ (読取専用)"
                            } else if st.backup_mode == "managed" {
                                "管理バックアップ"
                            } else if st.access_mode == "read_only" {
                                "読取専用"
                            } else {
                                "管理対象"
                            };
                            ui.label(role_label);
                            ui.label(format!("{}", st.present_files));
                            ui.label(human_bytes(st.present_bytes.max(0) as u64));
                            if st.missing_files > 0 {
                                ui.colored_label(
                                    egui::Color32::from_rgb(215, 130, 40),
                                    format!("{}", st.missing_files),
                                );
                            } else {
                                ui.label("0");
                            }
                            ui.small(&st.root_path);
                            ui.end_row();
                        }
                    });
            });
        });

        if let Some(cmd) = pending_rec {
            self.trigger_recommended_action(ctx, &cmd);
        }
    }

    fn render_dashboard_cards(&self, ui: &mut egui::Ui, report: &CheckReport) {
        ui.columns(3, |cols| {
            // Card 1: Library totals
            egui::Frame::group(cols[0].style()).show(&mut cols[0], |ui| {
                ui.small("ライブラリ規模");
                ui.heading(format!("{} アセット", report.total_assets));
                ui.label(format!(
                    "ユニークファイル: {} 件",
                    report.total_contents
                ));
                ui.label(format!("総容量: {}", human_bytes(report.total_bytes)));
                ui.small(format!("DB: {}", report.db_path));
            });

            // Card 2: Backup coverage
            egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                ui.small("バックアップ達成率");
                let pct = report.backed_up_percent;
                let color = if report.unbacked_contents == 0 {
                    egui::Color32::from_rgb(40, 165, 85)
                } else if pct >= 95.0 {
                    egui::Color32::from_rgb(70, 150, 220)
                } else {
                    egui::Color32::from_rgb(215, 130, 40)
                };
                ui.colored_label(
                    color,
                    egui::RichText::new(format!("{pct:.1}%")).heading().strong(),
                );
                let frac = (pct / 100.0).clamp(0.0, 1.0) as f32;
                ui.add(egui::ProgressBar::new(frac).show_percentage());
                ui.small(format!(
                    "保護済み: {} / {} 件  |  2+ 障害ドメイン: {:.1}% ({} 件)",
                    report.backed_up_contents,
                    report.total_contents,
                    report.backed_up_2plus_percent,
                    report.backed_up_2plus_contents
                ));
                if report.unbacked_contents == 0 {
                    ui.colored_label(
                        egui::Color32::from_rgb(40, 165, 85),
                        "未バックアップ: 0 件",
                    );
                } else {
                    ui.colored_label(
                        egui::Color32::from_rgb(215, 130, 40),
                        format!(
                            "未バックアップ: {} 件 ({})",
                            report.unbacked_contents,
                            human_bytes(report.unbacked_bytes)
                        ),
                    );
                    let breakdown: Vec<String> = report
                        .unbacked_by_storage
                        .iter()
                        .take(3)
                        .map(|u| {
                            format!(
                                "{}: {} ({})",
                                u.storage_id,
                                u.contents,
                                human_bytes(u.bytes)
                            )
                        })
                        .collect();
                    if !breakdown.is_empty() {
                        ui.small(breakdown.join(" / "));
                    }
                }
            });

            // Card 3: Attention items
            egui::Frame::group(cols[2].style()).show(&mut cols[2], |ui| {
                ui.small("注意が必要な項目");
                let has_alerts = report.missing_files > 0
                    || report.recent_failed_journal > 0
                    || report.incomplete_journal > 0;
                if !has_alerts {
                    ui.colored_label(
                        egui::Color32::from_rgb(40, 165, 85),
                        egui::RichText::new("異常なし").heading(),
                    );
                } else {
                    ui.colored_label(
                        egui::Color32::from_rgb(215, 130, 40),
                        egui::RichText::new("確認項目あり").heading(),
                    );
                }
                ui.label(format!("missing ファイル: {} 件", report.missing_files));
                ui.label(format!(
                    "直近 failed / conflict: {} 件",
                    report.recent_failed_journal
                ));
                ui.label(format!("未完了ジャーナル: {} 件", report.incomplete_journal));
            });
        });
    }

    fn trigger_recommended_action(&mut self, ctx: &egui::Context, cmd: &str) {
        if cmd.starts_with("wingpv backup") {
            self.view = ActiveView::Backup;
            let args = build_backup_args(&self.config_path, &self.backup_params, true);
            let key = format!("backup|{}", args.join("\x1f"));
            self.run_cli(ctx, args, Some(key));
        } else if cmd.contains("--unbacked") {
            self.view = ActiveView::FindExport;
            self.find_params = FindParams {
                unbacked: true,
                limit: "100".to_string(),
                ..Default::default()
            };
            let args = build_find_args(&self.config_path, &self.find_params, None);
            self.run_cli(ctx, args, None);
        } else if cmd.contains("--presence missing") {
            self.view = ActiveView::FindExport;
            self.find_params = FindParams {
                presence: "missing".to_string(),
                limit: "100".to_string(),
                ..Default::default()
            };
            let args = build_find_args(&self.config_path, &self.find_params, None);
            self.run_cli(ctx, args, None);
        } else if cmd.contains("journal --state failed") {
            self.view = ActiveView::Expert;
            self.journal_params = JournalParams {
                state: "failed".to_string(),
                ..Default::default()
            };
            let args = build_journal_args(&self.config_path, false, &self.journal_params);
            self.run_cli(ctx, args, None);
        } else if cmd.starts_with("wingpv journal --recover")
            || cmd.starts_with("wingpv recover")
        {
            self.view = ActiveView::Organize;
            self.organize_section = OrganizeSection::RecoverJournal;
            let args = build_recover_args(&self.config_path, &self.recover_params, true);
            let key = format!("recover|{}", args.join("\x1f"));
            self.run_cli(ctx, args, Some(key));
        } else if cmd.contains("journal --incomplete") {
            self.view = ActiveView::Expert;
            self.journal_params = JournalParams {
                incomplete: true,
                ..Default::default()
            };
            let args = build_journal_args(&self.config_path, false, &self.journal_params);
            self.run_cli(ctx, args, None);
        } else if cmd.contains("stats --coverage") || cmd.contains("stats storage --coverage") {
            self.view = ActiveView::Expert;
            self.stats_params.category = StatsCategoryUi::Storage;
            self.stats_params.storage.coverage = true;
            let args = build_stats_args(&self.config_path, false, &self.stats_params);
            self.run_cli(ctx, args, None);
        }
    }

    fn render_card_import_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.heading("カード取り込み（SD / CFexpress）");
        ui.colored_label(
            egui::Color32::from_rgb(70, 145, 215),
            "※ カードは完全に読み取り専用として扱います（カード内の写真は削除しません）。既に取り込み済みの写真はハッシュ照合で自動スキップされます。",
        );
        ui.add_space(6.0);

        let writable_storages: Vec<(String, String)> = self
            .draft
            .storages
            .iter()
            .filter(|s| {
                !s.id.trim().is_empty()
                    && s.access_mode == AccessMode::Managed
                    && s.backup_mode != BackupMode::External
                    && s.tier != StorageTier::Backup
                    && s.tier != StorageTier::Quarantine
            })
            .map(|s| (s.id.clone(), format!("{} ({})", s.id, s.root)))
            .collect();

        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new("import_grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("カード元フォルダ (DCIM 等):");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.import_params.source_dir)
                                .desired_width(360.0)
                                .hint_text(r"例: L:\DCIM"),
                        );
                        if ui.button("カード選択...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.import_params.source_dir = dir.to_string_lossy().into_owned();
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("取り込み先ストレージ:");
                    let selected_label = if self.import_params.dst_storage_id.trim().is_empty() {
                        if self.import_params.advanced_mode {
                            "(選択してください)"
                        } else {
                            "自動選択（最優先のオンライン hot ストレージ）"
                        }
                    } else {
                        writable_storages
                            .iter()
                            .find(|(id, _)| *id == self.import_params.dst_storage_id)
                            .map(|(_, lbl)| lbl.as_str())
                            .unwrap_or(self.import_params.dst_storage_id.as_str())
                    };
                    egui::ComboBox::from_id_salt("import_dst_storage")
                        .selected_text(selected_label)
                        .width(360.0)
                        .show_ui(ui, |ui| {
                            if !self.import_params.advanced_mode {
                                ui.selectable_value(
                                    &mut self.import_params.dst_storage_id,
                                    String::new(),
                                    "自動選択（最優先のオンライン hot ストレージ）",
                                );
                            }
                            for (id, label) in &writable_storages {
                                ui.selectable_value(
                                    &mut self.import_params.dst_storage_id,
                                    id.clone(),
                                    label,
                                );
                            }
                        });
                    ui.end_row();

                    ui.label("イベント名サフィックス (任意):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.import_params.subdir)
                            .desired_width(220.0)
                            .hint_text("例: haneda → 2026_08_15_haneda"),
                    );
                    ui.end_row();
                });

            ui.add_space(4.0);
            ui.collapsing("詳細オプション（日付レイアウト・カメラフォルダ・サイドカー）", |ui| {
                ui.checkbox(
                    &mut self.import_params.advanced_mode,
                    "詳細オプションを有効にする (--layout / --no-camera-dir / --no-sidecars)",
                );
                ui.add_enabled_ui(self.import_params.advanced_mode, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("日付フォルダ形式:");
                        egui::ComboBox::from_id_salt("import_date_layout")
                            .selected_text(&self.import_params.date_layout)
                            .width(190.0)
                            .show_ui(ui, |ui| {
                                for opt in [
                                    "YYYY/YYYY_MM_DD",
                                    "YYYY/MM/YYYY_MM_DD",
                                    "YYYY-MM-DD",
                                    "flat",
                                ] {
                                    ui.selectable_value(
                                        &mut self.import_params.date_layout,
                                        opt.to_string(),
                                        opt,
                                    );
                                }
                            });
                        ui.checkbox(
                            &mut self.import_params.preserve_camera_dir,
                            "カメラフォルダ維持 (100EOSR5等)",
                        );
                        ui.checkbox(
                            &mut self.import_params.include_sidecars,
                            "サイドカー (.xmp/.thm) も取り込む",
                        );
                    });
                });
            });

            ui.add_space(8.0);
            let can_preview = !self.import_params.source_dir.trim().is_empty()
                && (!self.import_params.advanced_mode
                    || !self.import_params.dst_storage_id.trim().is_empty());
            let preview_args =
                build_import_args(&self.config_path, &self.import_params, true);
            let preview_key = format!("import|{}", preview_args.join("\x1f"));

            match self.render_two_step_controls(
                ui,
                &preview_key,
                can_preview,
                "1. 取り込み予定をプレビュー (--dry-run)",
                "2. 取り込みを実行",
                "プレビュー内容を確認しました",
            ) {
                StepClick::Preview => self.run_cli(ctx, preview_args, Some(preview_key)),
                StepClick::Execute => {
                    let exec_args =
                        build_import_args(&self.config_path, &self.import_params, false);
                    self.run_cli(ctx, exec_args, None);
                }
                StepClick::None => {}
            }
        });

        ui.separator();
        self.render_runner_output(ui);
    }

    fn render_backup_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.heading("バックアップ同期");
        ui.colored_label(
            egui::Color32::from_rgb(70, 145, 215),
            "※ 書き込み許可済みの Managed Backup 先へ、未バックアップの写真だけを検証コピーします。External（読み取り専用）バックアップには一切書き込みません。",
        );
        ui.add_space(6.0);

        let managed_backups: Vec<(String, String, Option<bool>)> = self
            .draft
            .storages
            .iter()
            .filter(|s| {
                !s.id.trim().is_empty()
                    && s.tier == StorageTier::Backup
                    && s.backup_mode == BackupMode::Managed
                    && s.access_mode == AccessMode::Managed
            })
            .map(|s| {
                let online = self.storage_probe.status(&s.root);
                (s.id.clone(), format!("{} ({})", s.id, s.root), online)
            })
            .collect();

        let external_backups: Vec<String> = self
            .draft
            .storages
            .iter()
            .filter(|s| s.backup_mode == BackupMode::External)
            .map(|s| format!("{} ({})", s.id, s.root))
            .collect();

        if let Some(report) = self.check_fetcher.snapshot().report {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                if report.unbacked_contents == 0 {
                    ui.colored_label(
                        egui::Color32::from_rgb(40, 165, 85),
                        "現在の状態: 未バックアップは 0 件です（すべてバックアップ済み）",
                    );
                } else {
                    ui.colored_label(
                        egui::Color32::from_rgb(215, 130, 40),
                        format!(
                            "未バックアップ: {} 件 / {}（バックアップ達成率 {:.1}%）",
                            report.unbacked_contents,
                            human_bytes(report.unbacked_bytes),
                            report.backed_up_percent
                        ),
                    );
                }
            });
            ui.add_space(4.0);
        }

        egui::Frame::group(ui.style()).show(ui, |ui| {
            if managed_backups.is_empty() {
                ui.colored_label(
                    egui::Color32::from_rgb(210, 130, 40),
                    "Managed Backup ストレージが設定されていません。「設定・ウィザード」でバックアップ先（managed）を追加してください。",
                );
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.label("設定済み Managed Backup:");
                    for (id, _, online) in &managed_backups {
                        let (badge, color) = match online {
                            Some(true) => (
                                format!("● {id} (接続中)"),
                                egui::Color32::from_rgb(40, 165, 85),
                            ),
                            Some(false) => (
                                format!("○ {id} (未接続)"),
                                egui::Color32::from_rgb(170, 135, 50),
                            ),
                            None => (
                                format!("… {id} (確認中)"),
                                egui::Color32::from_rgb(130, 145, 165),
                            ),
                        };
                        ui.colored_label(color, badge);
                    }
                    if ui.small_button("再確認").clicked() {
                        self.probe_configured_storages(ctx, true);
                    }
                });
            }
            if !external_backups.is_empty() {
                ui.small(format!(
                    "保護対象（外部管理 / 読取専用）: {}",
                    external_backups.join(", ")
                ));
            }
            ui.add_space(4.0);

            let all_ids = self.all_storage_ids();
            egui::Grid::new("backup_grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("同期先 (--to):");
                    let to_label = if self.backup_params.to_storage.trim().is_empty() {
                        if self.backup_params.advanced_mode {
                            "(1 つ選択してください)"
                        } else {
                            "すべて（オンラインの Managed Backup 全件）"
                        }
                    } else {
                        self.backup_params.to_storage.as_str()
                    };
                    egui::ComboBox::from_id_salt("backup_to_combo")
                        .selected_text(to_label)
                        .width(340.0)
                        .show_ui(ui, |ui| {
                            if !self.backup_params.advanced_mode {
                                ui.selectable_value(
                                    &mut self.backup_params.to_storage,
                                    String::new(),
                                    "すべて（オンラインの Managed Backup 全件）",
                                );
                            }
                            for (id, lbl, _) in &managed_backups {
                                ui.selectable_value(
                                    &mut self.backup_params.to_storage,
                                    id.clone(),
                                    lbl,
                                );
                            }
                        });
                    ui.end_row();

                    ui.label("同期元 (--from / 任意):");
                    let from_label = if self.backup_params.from_storage.trim().is_empty() {
                        "すべて（オンラインの全ストレージ）"
                    } else {
                        self.backup_params.from_storage.as_str()
                    };
                    egui::ComboBox::from_id_salt("backup_from_combo")
                        .selected_text(from_label)
                        .width(340.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.backup_params.from_storage,
                                String::new(),
                                "すべて（オンラインの全ストレージ）",
                            );
                            for id in &all_ids {
                                ui.selectable_value(
                                    &mut self.backup_params.from_storage,
                                    id.clone(),
                                    id,
                                );
                            }
                        });
                    ui.end_row();
                });

            ui.add_space(4.0);
            ui.collapsing("詳細オプション（単一同期先・件数制限・クールダウン・サイドカー）", |ui| {
                ui.checkbox(
                    &mut self.backup_params.advanced_mode,
                    "詳細オプションを有効にする (--limit / --cooldown / --no-sidecars)",
                );
                ui.add_enabled_ui(self.backup_params.advanced_mode, |ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut self.backup_params.include_sidecars,
                            "サイドカー (.xmp/.thm) も同期",
                        );
                        ui.label("最大件数:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.backup_params.limit)
                                .desired_width(70.0)
                                .hint_text("無制限"),
                        );
                        ui.label("クールダウン: 毎");
                        ui.add(
                            egui::DragValue::new(&mut self.backup_params.cooldown_every)
                                .range(0..=50_000),
                        );
                        ui.label("件ごとに");
                        ui.add(
                            egui::DragValue::new(&mut self.backup_params.cooldown_secs)
                                .range(0..=300),
                        );
                        ui.label("秒");
                    });
                });
            });

            ui.add_space(8.0);
            let can_preview = !managed_backups.is_empty()
                && (!self.backup_params.advanced_mode
                    || !self.backup_params.to_storage.trim().is_empty());
            let preview_args = build_backup_args(&self.config_path, &self.backup_params, true);
            let preview_key = format!("backup|{}", preview_args.join("\x1f"));

            match self.render_two_step_controls(
                ui,
                &preview_key,
                can_preview,
                "1. バックアップ予定をプレビュー (--dry-run)",
                "2. バックアップを実行",
                "プレビュー内容を確認しました",
            ) {
                StepClick::Preview => self.run_cli(ctx, preview_args, Some(preview_key)),
                StepClick::Execute => {
                    let exec_args =
                        build_backup_args(&self.config_path, &self.backup_params, false);
                    self.run_cli(ctx, exec_args, None);
                }
                StepClick::None => {}
            }
        });

        ui.separator();
        self.render_runner_output(ui);
    }

    fn render_find_export_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let running = self.runner.is_running();
        ui.heading("写真の検索・書き出し (find)");
        ui.add_space(4.0);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new("find_filters_grid")
                .num_columns(4)
                .spacing([10.0, 5.0])
                .show(ui, |ui| {
                    ui.label("ストレージ:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.find_params.storage)
                            .desired_width(170.0)
                            .hint_text("空で全体"),
                    );
                    ui.label("形式 (cr3/jpeg等):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.find_params.ext_format)
                            .desired_width(140.0),
                    );
                    ui.end_row();

                    ui.label("カメラ:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.find_params.camera)
                            .desired_width(170.0)
                            .hint_text("例: R5"),
                    );
                    ui.label("レンズ:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.find_params.lens)
                            .desired_width(170.0)
                            .hint_text("例: 100-500"),
                    );
                    ui.end_row();

                    ui.label("撮影日 (開始〜終了):");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find_params.from)
                                .desired_width(82.0)
                                .hint_text("YYYY-MM-DD"),
                        );
                        ui.label("〜");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find_params.to)
                                .desired_width(82.0)
                                .hint_text("YYYY-MM-DD"),
                        );
                    });
                    ui.label("パス部分一致:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.find_params.path_contains)
                            .desired_width(170.0)
                            .hint_text("例: 2025_05"),
                    );
                    ui.end_row();

                    ui.label("焦点距離 (mm) / 最小ISO:");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find_params.min_focal)
                                .desired_width(48.0)
                                .hint_text("min"),
                        );
                        ui.label("〜");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find_params.max_focal)
                                .desired_width(48.0)
                                .hint_text("max"),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find_params.min_iso)
                                .desired_width(54.0)
                                .hint_text("ISO"),
                        );
                    });
                    ui.label("状態 / 役割 / 件数:");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("find_presence")
                            .selected_text(&self.find_params.presence)
                            .width(82.0)
                            .show_ui(ui, |ui| {
                                for p in ["present", "missing", "corrupted", "all"] {
                                    ui.selectable_value(
                                        &mut self.find_params.presence,
                                        p.to_string(),
                                        p,
                                    );
                                }
                            });
                        egui::ComboBox::from_id_salt("find_role")
                            .selected_text(if self.find_params.role.is_empty() {
                                "全役割"
                            } else {
                                self.find_params.role.as_str()
                            })
                            .width(80.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.find_params.role,
                                    String::new(),
                                    "全役割",
                                );
                                for r in ["original", "backup", "exported", "sidecar"] {
                                    ui.selectable_value(
                                        &mut self.find_params.role,
                                        r.to_string(),
                                        r,
                                    );
                                }
                            });
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find_params.limit)
                                .desired_width(48.0),
                        );
                    });
                    ui.end_row();
                });

            ui.horizontal(|ui| {
                ui.checkbox(&mut self.find_params.unbacked, "未バックアップのみ (--unbacked)");
                ui.checkbox(&mut self.find_params.json_output, "JSON 出力");
                ui.separator();
                ui.add_enabled_ui(!running, |ui| {
                    if ui.button("検索する（読み取り専用）").clicked() {
                        let args = build_find_args(&self.config_path, &self.find_params, None);
                        self.run_cli(ctx, args, None);
                    }
                    if ui.small_button("条件クリア").clicked() {
                        self.find_params = FindParams::default();
                    }
                });
            });
        });

        ui.add_space(6.0);

        // Two-step export (--copy-to)
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.strong("検索結果の安全な書き出し（非破壊ハッシュ検証コピー: --copy-to）");
            ui.horizontal(|ui| {
                ui.label("書き出し先フォルダ:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.find_params.copy_to)
                        .desired_width(300.0)
                        .hint_text("作業用 SSD 等のコピー先を指定"),
                );
                if ui.button("選択...").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        self.find_params.copy_to = dir.to_string_lossy().into_owned();
                    }
                }
                ui.checkbox(
                    &mut self.find_params.with_companions,
                    "ペア RAW/JPEG・XMP を同梱",
                );
                ui.checkbox(&mut self.find_params.flat, "フラット配置 (--flat)");
            });

            ui.add_space(4.0);
            let can_copy = !self.find_params.copy_to.trim().is_empty();
            let preview_args = build_find_args(&self.config_path, &self.find_params, Some(true));
            let preview_key = format!("find_copy|{}", preview_args.join("\x1f"));
            match self.render_two_step_controls(
                ui,
                &preview_key,
                can_copy,
                "1. コピー予定をプレビュー (--dry-run)",
                "2. コピーを実行",
                "コピー予定を確認しました",
            ) {
                StepClick::Preview => self.run_cli(ctx, preview_args, Some(preview_key)),
                StepClick::Execute => {
                    let exec_args =
                        build_find_args(&self.config_path, &self.find_params, Some(false));
                    self.run_cli(ctx, exec_args, None);
                }
                StepClick::None => {}
            }
        });

        ui.separator();
        self.render_runner_output(ui);
    }

    fn render_organize_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let running = self.runner.is_running();
        ui.heading("整理・保守（すべて 2 段階プレビュー確認付き）");
        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.organize_section,
                OrganizeSection::DuplicatesQuarantine,
                "重複の整理・隔離/復元",
            );
            ui.selectable_value(
                &mut self.organize_section,
                OrganizeSection::LinkDerivatives,
                "レタッチ派生物の紐付け",
            );
            ui.selectable_value(
                &mut self.organize_section,
                OrganizeSection::PruneMissing,
                "missing レコード掃除",
            );
            ui.selectable_value(
                &mut self.organize_section,
                OrganizeSection::NormalizeLenses,
                "レンズ名の正規化",
            );
            ui.selectable_value(
                &mut self.organize_section,
                OrganizeSection::VerifyIntegrity,
                "破損検証 (verify)",
            );
            ui.selectable_value(
                &mut self.organize_section,
                OrganizeSection::RecoverJournal,
                "ジャーナル解消・一時ファイル掃除 (recover)",
            );
        });
        ui.add_space(6.0);

        match self.organize_section {
            OrganizeSection::DuplicatesQuarantine => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.strong("1) 重複ファイルの検出（読み取り専用）");
                    ui.horizontal(|ui| {
                        ui.label("対象ストレージ (任意):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.duplicates_storage)
                                .desired_width(150.0)
                                .hint_text("空で全体"),
                        );
                        ui.checkbox(
                            &mut self.duplicates_include_backups,
                            "バックアップ内の重複も表示（保護マーク付き）",
                        );
                        ui.add_enabled_ui(!running, |ui| {
                            if ui.button("重複一覧を表示 (duplicates)").clicked() {
                                let args = build_duplicates_args(
                                    &self.config_path,
                                    false,
                                    &self.duplicates_storage,
                                    self.duplicates_include_backups,
                                    50,
                                );
                                self.run_cli(ctx, args, None);
                            }
                            if ui.button("現在の隔離一覧 (quarantine --list)").clicked() {
                                let args = build_quarantine_list_args(&self.config_path);
                                self.run_cli(ctx, args, None);
                            }
                        });
                    });

                    ui.separator();
                    ui.strong("2) 重複ファイルの安全隔離 (duplicates --quarantine)");
                    ui.small("※ 健全な keep コピーが確認できた重複のみを隔離します。read_only / external バックアップには一切触れません。");
                    ui.horizontal_wrapped(|ui| {
                        ui.label("対象ストレージ:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.quarantine_params.storage)
                                .desired_width(130.0)
                                .hint_text("任意"),
                        );
                        ui.label("隔離先フォルダ (--to):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.quarantine_params.to_dir)
                                .desired_width(180.0)
                                .hint_text("tier=quarantine設定時は空可"),
                        );
                        if ui.small_button("選択...").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.quarantine_params.to_dir = dir.to_string_lossy().into_owned();
                            }
                        }
                        ui.label("最大グループ:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.quarantine_params.limit)
                                .desired_width(50.0),
                        );
                    });

                    let q_preview = build_quarantine_duplicates_args(
                        &self.config_path,
                        &self.quarantine_params,
                        true,
                    );
                    let q_key = format!("quarantine|{}", q_preview.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &q_key,
                        true,
                        "1. 隔離予定をプレビュー (--dry-run)",
                        "2. 重複を隔離実行",
                        "隔離対象を確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, q_preview, Some(q_key)),
                        StepClick::Execute => {
                            let exec_args = build_quarantine_duplicates_args(
                                &self.config_path,
                                &self.quarantine_params,
                                false,
                            );
                            self.run_cli(ctx, exec_args, None);
                        }
                        StepClick::None => {}
                    }

                    ui.separator();
                    ui.strong("3) 隔離済みファイルの復元 (restore)");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.quarantine_params.restore_all, "全件復元 (--all)");
                        ui.add_enabled_ui(!self.quarantine_params.restore_all, |ui| {
                            ui.label("隔離 ID:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.quarantine_params.restore_id)
                                    .desired_width(80.0)
                                    .hint_text("例: 1"),
                            );
                        });
                    });
                    let can_restore = self.quarantine_params.restore_all
                        || self
                            .quarantine_params
                            .restore_id
                            .trim()
                            .parse::<i64>()
                            .is_ok();
                    let r_preview =
                        build_restore_args(&self.config_path, &self.quarantine_params, true);
                    let r_key = format!("restore|{}", r_preview.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &r_key,
                        can_restore,
                        "1. 復元予定をプレビュー (--dry-run)",
                        "2. 復元を実行",
                        "復元予定を確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, r_preview, Some(r_key)),
                        StepClick::Execute => {
                            let exec_args = build_restore_args(
                                &self.config_path,
                                &self.quarantine_params,
                                false,
                            );
                            self.run_cli(ctx, exec_args, None);
                        }
                        StepClick::None => {}
                    }
                });
            }

            OrganizeSection::LinkDerivatives => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.strong("レタッチ・縮小 JPEG を元アセットへ安全紐付け (derivatives --link)");
                    ui.small("※ 撮影日時・ファイル名・EXIF ガードを満たす候補のみを role='exported' として元 Asset へ統合します（実ファイルは変更しません）。");
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("候補ストレージ (任意):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.link_params.storage)
                                .desired_width(140.0),
                        );
                        ui.label("パス部分一致 (任意):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.link_params.path_contains)
                                .desired_width(160.0),
                        );
                        ui.checkbox(&mut self.link_params.raw_only, "RAW 親のみ (--raw-only)");
                    });
                    ui.add_space(6.0);
                    let preview_args =
                        build_link_derivatives_args(&self.config_path, &self.link_params, true);
                    let key = format!("link_deriv|{}", preview_args.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &key,
                        true,
                        "1. 紐付け予定をプレビュー (--dry-run)",
                        "2. 紐付けを実行",
                        "紐付け対象を確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, preview_args, Some(key)),
                        StepClick::Execute => {
                            let exec = build_link_derivatives_args(
                                &self.config_path,
                                &self.link_params,
                                false,
                            );
                            self.run_cli(ctx, exec, None);
                        }
                        StepClick::None => {}
                    }
                });
            }

            OrganizeSection::PruneMissing => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.strong("不要な missing レコードの DB 掃除 (missing --prune)");
                    ui.small("※ 確認済みの presence='missing' 行だけを SQLite カタログから削除します。ディスク上の実ファイルには一切触れません。");
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("対象ストレージ (任意):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.prune_params.storage)
                                .desired_width(150.0),
                        );
                        ui.label("パス部分一致 (例: ._ ):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.prune_params.path_contains)
                                .desired_width(160.0),
                        );
                        ui.label("表示件数:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.prune_params.show)
                                .desired_width(55.0),
                        );
                    });
                    ui.add_space(6.0);
                    let preview_args =
                        build_prune_missing_args(&self.config_path, &self.prune_params, true);
                    let key = format!("prune_missing|{}", preview_args.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &key,
                        true,
                        "1. 削除予定をプレビュー (--dry-run)",
                        "2. missing レコードを掃除実行",
                        "削除対象レコードを確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, preview_args, Some(key)),
                        StepClick::Execute => {
                            let exec = build_prune_missing_args(
                                &self.config_path,
                                &self.prune_params,
                                false,
                            );
                            self.run_cli(ctx, exec, None);
                        }
                        StepClick::None => {}
                    }
                });
            }

            OrganizeSection::NormalizeLenses => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.strong("レンズ名の正規化 (normalize-lenses)");
                    ui.small("※ 再スキャン不要で、設定ファイルの [exif.lens_aliases] を既存 DB レコードへ再適用します。");
                    ui.add_space(6.0);
                    let preview_args = build_normalize_lenses_args(&self.config_path, false, true);
                    let key = format!("norm_lenses|{}", preview_args.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &key,
                        true,
                        "1. 変更予定をプレビュー (--dry-run)",
                        "2. レンズ正規化を実行",
                        "変更予定を確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, preview_args, Some(key)),
                        StepClick::Execute => {
                            let exec = build_normalize_lenses_args(&self.config_path, false, false);
                            self.run_cli(ctx, exec, None);
                        }
                        StepClick::None => {}
                    }
                });
            }

            OrganizeSection::VerifyIntegrity => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.strong("ディスク実体のハッシュ再計算・破損検証 (verify)");
                    ui.small("※ サイレントビットロットや欠損を検知します（ディスクは完全読み取り専用。本番実行で last_verified_at とジャーナルを更新します）。");
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("対象ストレージ (任意):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.verify_params.storage)
                                .desired_width(140.0),
                        );
                        ui.label("未検証日数 (--older-than-days):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.verify_params.older_than_days)
                                .desired_width(60.0)
                                .hint_text("任意"),
                        );
                        ui.label("上限件数:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.verify_params.limit)
                                .desired_width(65.0)
                                .hint_text("0=無制限"),
                        );
                        ui.label("クールダウン: 毎");
                        ui.add(
                            egui::DragValue::new(&mut self.verify_params.cooldown_every)
                                .range(0..=50_000),
                        );
                        ui.label("件/");
                        ui.add(
                            egui::DragValue::new(&mut self.verify_params.cooldown_secs)
                                .range(0..=300),
                        );
                        ui.label("秒");
                    });
                    ui.add_space(6.0);
                    let preview_args =
                        build_verify_args(&self.config_path, &self.verify_params, true);
                    let key = format!("verify|{}", preview_args.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &key,
                        true,
                        "1. 検証テスト (--dry-run / DB非更新)",
                        "2. 検証を実行して DB に記録",
                        "検証結果を確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, preview_args, Some(key)),
                        StepClick::Execute => {
                            let exec =
                                build_verify_args(&self.config_path, &self.verify_params, false);
                            self.run_cli(ctx, exec, None);
                        }
                        StepClick::None => {}
                    }
                });
            }

            OrganizeSection::RecoverJournal => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("未完了ジャーナル解消・中断一時ファイル掃除 (recover)");
                        ui.add_enabled_ui(!running, |ui| {
                            if ui.small_button("未完了ジャーナル一覧 (journal --incomplete)").clicked() {
                                let jp = JournalParams {
                                    incomplete: true,
                                    ..Default::default()
                                };
                                let args = build_journal_args(&self.config_path, false, &jp);
                                self.run_cli(ctx, args, None);
                            }
                        });
                    });
                    ui.small("※ 途中中断で残った未完了ジャーナル（planned 等）を安全に rolled_back へ解消します。`--cleanup-tmp` を有効にすると、書き込み可能ストレージ上の古い `.wingpv-copy-*.tmp` のみ掃除します（read_only / external バックアップは保護）。");
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(
                            &mut self.recover_params.cleanup_tmp,
                            "古い中断一時ファイル (.wingpv-copy-*.tmp) も掃除 (--cleanup-tmp)",
                        );
                        ui.add_enabled_ui(self.recover_params.cleanup_tmp, |ui| {
                            ui.label("対象ストレージ (任意):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.recover_params.storage)
                                    .desired_width(130.0),
                            );
                            ui.label("最小経過時間 (分):");
                            ui.add(
                                egui::DragValue::new(&mut self.recover_params.min_age_mins)
                                    .range(0..=1440),
                            );
                        });
                        ui.label("最大ジャーナル件数:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.recover_params.limit)
                                .desired_width(55.0)
                                .hint_text("無制限"),
                        );
                    });
                    ui.add_space(6.0);
                    let preview_args =
                        build_recover_args(&self.config_path, &self.recover_params, true);
                    let key = format!("recover|{}", preview_args.join("\x1f"));
                    match self.render_two_step_controls(
                        ui,
                        &key,
                        true,
                        "1. 解消・掃除予定をプレビュー (--dry-run)",
                        "2. recover を実行",
                        "解消・掃除予定を確認しました",
                    ) {
                        StepClick::Preview => self.run_cli(ctx, preview_args, Some(key)),
                        StepClick::Execute => {
                            let exec =
                                build_recover_args(&self.config_path, &self.recover_params, false);
                            self.run_cli(ctx, exec, None);
                        }
                        StepClick::None => {}
                    }
                });
            }
        }

        ui.separator();
        self.render_runner_output(ui);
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

    fn render_expert_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let running = self.runner.is_running();
        ui.heading("上級者向けツール（scan / stats / manifest / journal）");
        ui.add_space(4.0);

        // Quick inspection & stats
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.query_json, "JSON (--format json)");
                ui.separator();
                ui.add_enabled_ui(!running, |ui| {
                    if ui.button("db init (DB 初期化)").clicked() {
                        let mut args =
                            build_simple_args(&self.config_path, self.query_json, "db");
                        args.push("init".to_string());
                        self.run_cli(ctx, args, None);
                    }
                    if ui.button("check").clicked() {
                        let args = build_simple_args(&self.config_path, self.query_json, "check");
                        self.run_cli(ctx, args, None);
                    }
                    if ui.button("db status").clicked() {
                        let mut args =
                            build_simple_args(&self.config_path, self.query_json, "db");
                        args.push("status".to_string());
                        self.run_cli(ctx, args, None);
                    }
                    if ui.button("stats").clicked() {
                        let args =
                            build_stats_args(&self.config_path, self.query_json, &self.stats_params);
                        self.run_cli(ctx, args, None);
                    }
                });
            });
            ui.horizontal_wrapped(|ui| {
                ui.small("stats カテゴリ:");
                ui.selectable_value(
                    &mut self.stats_params.category,
                    StatsCategoryUi::Summary,
                    "概要 (summary)",
                );
                ui.selectable_value(
                    &mut self.stats_params.category,
                    StatsCategoryUi::Storage,
                    "ストレージ (storage)",
                );
                ui.selectable_value(
                    &mut self.stats_params.category,
                    StatsCategoryUi::Gear,
                    "機材 (gear)",
                );
                ui.selectable_value(
                    &mut self.stats_params.category,
                    StatsCategoryUi::Photos,
                    "撮影傾向 (photos)",
                );
                ui.separator();
                ui.checkbox(&mut self.stats_params.percent, "--percent");
            });
            ui.horizontal_wrapped(|ui| match self.stats_params.category {
                StatsCategoryUi::Summary => {
                    ui.small("全体サマリーを表示します（サブコマンドなし）。");
                }
                StatsCategoryUi::Storage => {
                    ui.small("storage オプション:");
                    ui.checkbox(&mut self.stats_params.storage.by_domain, "--by-domain");
                    ui.checkbox(&mut self.stats_params.storage.by_format, "--by-format");
                    ui.checkbox(&mut self.stats_params.storage.coverage, "--coverage");
                    ui.small("（未選択時は全て表示）");
                }
                StatsCategoryUi::Gear => {
                    ui.small("gear オプション:");
                    ui.checkbox(&mut self.stats_params.gear.history, "--history");
                    ui.checkbox(&mut self.stats_params.gear.cost, "--cost");
                    ui.checkbox(
                        &mut self.stats_params.gear.split_extenders,
                        "--split-extenders",
                    );
                    ui.small("（カメラ・レンズ別内訳を常に表示）");
                }
                StatsCategoryUi::Photos => {
                    ui.small("photos オプション:");
                    ui.checkbox(&mut self.stats_params.photos.by_year, "--by-year");
                    ui.checkbox(&mut self.stats_params.photos.focal, "--focal");
                    ui.checkbox(&mut self.stats_params.photos.focal_35mm, "--35mm");
                    ui.small("（未選択時は --by-year + --focal を表示）");
                }
            });
        });

        ui.add_space(4.0);

        // Scan & Journal
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("scan:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.scan_params.storage)
                        .desired_width(130.0)
                        .hint_text("storage ID (空=全体)"),
                );
                ui.checkbox(&mut self.scan_params.full, "--full");
                ui.label("クールダウン:");
                ui.add(
                    egui::DragValue::new(&mut self.scan_params.cooldown_every).range(0..=100_000),
                );
                ui.label("件/");
                ui.add(egui::DragValue::new(&mut self.scan_params.cooldown_secs).range(0..=300));
                ui.label("秒  --max-files:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.scan_params.max_files)
                        .desired_width(65.0)
                        .hint_text("無制限"),
                );
                ui.add_enabled_ui(!running, |ui| {
                    if ui.button("scan 開始").clicked() {
                        let args = build_scan_args(&self.config_path, &self.scan_params);
                        self.run_cli(ctx, args, None);
                    }
                });
            });

            ui.separator();

            ui.horizontal_wrapped(|ui| {
                ui.strong("journal:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.journal_params.op_type)
                        .desired_width(95.0)
                        .hint_text("op-type"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.journal_params.state)
                        .desired_width(95.0)
                        .hint_text("state (failed等)"),
                );
                ui.checkbox(&mut self.journal_params.incomplete, "--incomplete");
                ui.add(
                    egui::TextEdit::singleline(&mut self.journal_params.limit).desired_width(45.0),
                );
                ui.add_enabled_ui(!running, |ui| {
                    if ui.button("journal 表示").clicked() {
                        let args = build_journal_args(
                            &self.config_path,
                            self.query_json,
                            &self.journal_params,
                        );
                        self.run_cli(ctx, args, None);
                    }
                });
            });
        });

        ui.add_space(4.0);

        // Manifest import / export
        ui.collapsing("マニフェスト連携 (manifest export / manifest import)", |ui| {
            ui.horizontal(|ui| {
                ui.label("import JSONL:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.import_manifest_path).desired_width(260.0),
                );
                if ui.button("選択...").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("JSONL Manifest", &["jsonl", "json"])
                        .pick_file()
                    {
                        self.import_manifest_path = p.to_string_lossy().into_owned();
                    }
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.import_storage_override)
                        .desired_width(120.0)
                        .hint_text("--storage (任意)"),
                );
                ui.add_enabled_ui(!running && !self.import_manifest_path.trim().is_empty(), |ui| {
                    if ui.button("manifest import").clicked() {
                        let args = build_import_manifest_args(
                            &self.config_path,
                            Path::new(self.import_manifest_path.trim()),
                            &self.import_storage_override,
                        );
                        self.run_cli(ctx, args, None);
                    }
                });
            });

            ui.horizontal(|ui| {
                ui.label("export storage:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.export_storage_id).desired_width(130.0),
                );
                ui.label("出力先:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.export_output_path).desired_width(220.0),
                );
                if ui.button("保存先...").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("JSONL Manifest", &["jsonl"])
                        .set_file_name("manifest.jsonl")
                        .save_file()
                    {
                        self.export_output_path = p.to_string_lossy().into_owned();
                    }
                }
                ui.add_enabled_ui(
                    !running
                        && !self.export_storage_id.trim().is_empty()
                        && !self.export_output_path.trim().is_empty(),
                    |ui| {
                        if ui.button("manifest export").clicked() {
                            let args = build_export_manifest_args(
                                &self.config_path,
                                &self.export_storage_id,
                                Path::new(self.export_output_path.trim()),
                            );
                            self.run_cli(ctx, args, None);
                        }
                    },
                );
            });
        });

        ui.separator();
        self.render_runner_output(ui);
    }

    fn render_runner_output(&self, ui: &mut egui::Ui) {
        let snap = self.runner.snapshot();

        ui.horizontal(|ui| {
            if snap.running {
                ui.spinner();
                ui.strong("実行中...");
                if ui.button("中断 (Cancel)").clicked() {
                    self.runner.cancel();
                }
                if let Some(latest) = snap.stderr.lines().rev().find(|l| !l.trim().is_empty()) {
                    ui.separator();
                    ui.colored_label(
                        egui::Color32::from_rgb(70, 150, 220),
                        latest.trim(),
                    );
                }
            } else if let Some(st) = &snap.exit_status {
                let color = if snap.exit_code == Some(0) {
                    egui::Color32::from_rgb(40, 165, 85)
                } else {
                    egui::Color32::from_rgb(215, 70, 70)
                };
                ui.colored_label(color, egui::RichText::new(format!("結果: {st}")).strong());
                if snap.preview_key.is_some() && snap.exit_code == Some(0) {
                    ui.colored_label(
                        egui::Color32::from_rgb(70, 145, 215),
                        "（プレビュー完了 — 内容を確認して上の実行ボタンを押せます）",
                    );
                }
                if ui.small_button("出力クリア").clicked() {
                    self.runner.clear();
                }
            } else {
                ui.label("待機中");
            }
        });

        if !snap.command_line.is_empty() {
            ui.horizontal(|ui| {
                ui.small(format!("$ {}", snap.command_line));
                if ui.small_button("コマンドコピー").clicked() {
                    ui.ctx().copy_text(snap.command_line.clone());
                }
            });
        }

        let avail_h = ui.available_height().max(170.0);
        let half_w = (ui.available_width() - 16.0).max(200.0) * 0.62;
        let err_w = (ui.available_width() - 16.0 - half_w).max(160.0);

        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.strong("実行結果 (stdout)");
                    if !snap.stdout.is_empty() && ui.small_button("コピー").clicked() {
                        ui.ctx().copy_text(snap.stdout.clone());
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("stdout_scroll")
                    .max_height(avail_h - 24.0)
                    .stick_to_bottom(snap.running)
                    .show(ui, |ui| {
                        let mut stdout_view: &str = snap.stdout.as_str();
                        ui.add(
                            egui::TextEdit::multiline(&mut stdout_view)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(half_w)
                                .desired_rows(16),
                        );
                    });
            });

            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.strong("進捗・ログ (stderr)");
                    if !snap.stderr.is_empty() && ui.small_button("コピー").clicked() {
                        ui.ctx().copy_text(snap.stderr.clone());
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("stderr_scroll")
                    .max_height(avail_h - 24.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        let mut stderr_view: &str = snap.stderr.as_str();
                        ui.add(
                            egui::TextEdit::multiline(&mut stderr_view)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(err_w)
                                .desired_rows(16),
                        );
                    });
            });
        });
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

        self.render_top_bar(ctx);
        self.render_sidebar(ctx);

        egui::CentralPanel::default().show(ctx, |ui| match self.view {
            ActiveView::Home => self.render_home_view(ctx, ui),
            ActiveView::CardImport => self.render_card_import_view(ctx, ui),
            ActiveView::Backup => self.render_backup_view(ctx, ui),
            ActiveView::FindExport => self.render_find_export_view(ctx, ui),
            ActiveView::Organize => self.render_organize_view(ctx, ui),
            ActiveView::Setup => self.render_setup_view(ctx, ui),
            ActiveView::Expert => self.render_expert_view(ctx, ui),
        });
    }
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    fn path_round_trip_cannot_reuse_confirmation() {
        let config = PathBuf::from("not-created-e4.toml");
        let mut app = WingUiApp::with_config_path(config.clone());
        let original = app.wingpv_bin.clone();
        for (cfg, bin) in [
            (config.clone(), PathBuf::from("other-cli")),
            (PathBuf::from("other-config.toml"), original.clone()),
        ] {
            app.preview_config = Some((original.clone(), vec![]));
            app.confirmed_preview_key = Some("backup".into());
            app.set_paths(cfg, bin);
            app.set_paths(config.clone(), original.clone());
            assert!(app.preview_config.is_none());
            assert!(app.confirmed_preview_key.is_none());
        }
    }
}
