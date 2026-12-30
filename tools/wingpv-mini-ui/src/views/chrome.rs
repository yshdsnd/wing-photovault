use std::path::PathBuf;

use eframe::egui;

use crate::app::{ActiveView, WingUiApp};
use crate::jobs_model::count_job_buckets;
use crate::runner::detect_wingpv_binary;
use crate::ui_common::{COLOR_ERR, COLOR_INFO, COLOR_WARN};

pub(crate) fn render_top_bar(app: &mut WingUiApp, ctx: &egui::Context) {
    egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.label("設定:");
            ui.strong(app.config_path.display().to_string());
            if app.dirty {
                ui.colored_label(egui::Color32::from_rgb(220, 140, 40), "（未保存）");
            }

            if ui.small_button("開く...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("TOML Config", &["toml"])
                    .pick_file()
                {
                    app.load_from_path(p, ctx);
                }
            }
            if app.dirty && ui.small_button("保存").clicked() {
                let target = app.config_path.clone();
                if app.save_to_path(target) {
                    app.refresh_dashboard(ctx);
                }
            }
            if ui.small_button("別名保存...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("TOML Config", &["toml"])
                    .set_file_name("wing-photovault.toml")
                    .save_file()
                {
                    if app.save_to_path(p) {
                        app.refresh_dashboard(ctx);
                    }
                }
            }

            ui.separator();
            let paths_btn = if app.show_paths_bar {
                "パス設定を隠す"
            } else {
                "パス / バイナリ設定"
            };
            if ui.small_button(paths_btn).clicked() {
                app.show_paths_bar = !app.show_paths_bar;
            }

            if let Some((ok, msg)) = &app.status_banner {
                ui.separator();
                let color = if *ok {
                    egui::Color32::from_rgb(70, 150, 220)
                } else {
                    COLOR_ERR
                };
                ui.colored_label(color, msg);
            }
        });

        if app.show_paths_bar {
            ui.separator();
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!app.runner.is_running(), |ui| {
                    ui.label("設定ファイル:");
                    let mut cfg_str = app.config_path.to_string_lossy().into_owned();
                    if ui
                        .add(egui::TextEdit::singleline(&mut cfg_str).desired_width(280.0))
                        .changed()
                    {
                        app.set_paths(PathBuf::from(cfg_str), app.wingpv_bin.clone());
                    }
                    ui.label("wingpv バイナリ:");
                    let mut bin_str = app.wingpv_bin.to_string_lossy().into_owned();
                    if ui
                        .add(egui::TextEdit::singleline(&mut bin_str).desired_width(280.0))
                        .changed()
                    {
                        app.set_paths(app.config_path.clone(), PathBuf::from(bin_str));
                    }
                    if ui.small_button("選択...").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_file() {
                            app.set_paths(app.config_path.clone(), p);
                        }
                    }
                    if ui.small_button("自動検出").clicked() {
                        app.set_paths(app.config_path.clone(), detect_wingpv_binary());
                    }
                });
            });
        }
        ui.add_space(2.0);
    });
}

pub(crate) fn render_sidebar(app: &mut WingUiApp, ctx: &egui::Context) {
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

            let jobs_snap = app.jobs_monitor.snapshot();
            let (active_jobs, queued_jobs, attention_jobs) = count_job_buckets(&jobs_snap.jobs);
            let jobs_desc = if active_jobs > 0 || queued_jobs > 0 {
                format!("実行 {active_jobs} / 待機 {queued_jobs}")
            } else if attention_jobs > 0 {
                format!("要確認 {attention_jobs}")
            } else {
                "進捗・常駐管理".to_string()
            };

            let nav_items: Vec<(ActiveView, &str, String)> = vec![
                (ActiveView::Home, "ホーム", "状態・バックアップ率".to_string()),
                (ActiveView::Jobs, "ジョブ監視", jobs_desc),
                (
                    ActiveView::CardImport,
                    "カード取り込み",
                    "SD / CFexpress 取り込み".to_string(),
                ),
                (ActiveView::Backup, "バックアップ", "NAS 等へ安全同期".to_string()),
                (ActiveView::FindExport, "検索・書き出し", "条件検索とコピー".to_string()),
                (ActiveView::Organize, "整理・保守", "重複・派生物・missing".to_string()),
            ];

            for (target, title, desc) in &nav_items {
                let selected = app.view == *target;
                let resp = ui.add_sized(
                    [180.0, 42.0],
                    egui::SelectableLabel::new(selected, format!("{title}\n  {desc}")),
                );
                if resp.clicked() {
                    app.view = *target;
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
                let selected = app.view == target;
                let resp = ui.add_sized(
                    [180.0, 40.0],
                    egui::SelectableLabel::new(selected, format!("{title}\n  {desc}")),
                );
                if resp.clicked() {
                    app.view = target;
                }
                ui.add_space(2.0);
            }

            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.add_space(6.0);
                match app.draft.validate() {
                    Ok(()) => {
                        ui.colored_label(
                            egui::Color32::from_rgb(40, 160, 80),
                            format!("● 設定 OK ({} ストレージ)", app.draft.storages.len()),
                        );
                    }
                    Err(_) => {
                        ui.colored_label(
                            egui::Color32::from_rgb(210, 70, 70),
                            "● 設定にエラーあり",
                        );
                    }
                }
                if active_jobs > 0 || queued_jobs > 0 {
                    ui.colored_label(
                        COLOR_INFO,
                        format!("● ジョブ: 実行 {active_jobs} / 待機 {queued_jobs}"),
                    );
                } else if attention_jobs > 0 {
                    ui.colored_label(
                        COLOR_WARN,
                        format!("▲ ジョブ要確認: {attention_jobs} 件"),
                    );
                }
                if app.runner.is_running() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.small("タスク実行中...");
                    });
                }
            });
        });
}
