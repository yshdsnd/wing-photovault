use eframe::egui;

use crate::app::{ActiveView, OrganizeSection, WingUiApp};
use crate::check_model::{human_bytes, CheckReport};
use crate::runner::{
    build_backup_args, build_find_args, build_journal_args, build_recover_args, build_simple_args,
    build_stats_args, FindParams, JournalParams, StatsCategoryUi,
};
use crate::ui_common::{COLOR_OK, COLOR_WARN};

pub(crate) fn render_home_view(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    let running = app.runner.is_running();
    let snap = app.check_fetcher.snapshot();

    ui.horizontal(|ui| {
        ui.heading("ホーム（ライブラリ状況）");
        ui.separator();
        ui.add_enabled_ui(!snap.loading && app.config_path.is_file(), |ui| {
            if ui.button("最新の状態に更新 (check)").clicked() {
                app.refresh_dashboard(ctx);
            }
        });
        ui.add_enabled_ui(!running && app.config_path.is_file(), |ui| {
            if ui.button("差分スキャン実行 (scan)").clicked() {
                let args = build_simple_args(&app.config_path, false, "scan");
                app.view = ActiveView::Expert;
                app.run_cli(ctx, args, None);
            }
        });
        if snap.loading {
            ui.spinner();
            ui.small("チェック中...");
        }
    });
    ui.add_space(6.0);

    if !app.config_path.is_file() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.heading("はじめに: 写真フォルダを登録しましょう");
            ui.label("設定ファイル（wing-photovault.toml）がまだ作成されていません。設定ウィザードで写真フォルダとバックアップ先を登録してください。");
            ui.add_space(6.0);
            if ui.button("設定ウィザードを開く →").clicked() {
                app.view = ActiveView::Setup;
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
                    app.view = ActiveView::Setup;
                }
                if ui.button("再試行").clicked() {
                    app.refresh_dashboard(ctx);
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
        render_dashboard_cards(ui, &report);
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
                            ui.colored_label(COLOR_OK, "● 接続中");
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
                            ui.colored_label(COLOR_WARN, format!("{}", st.missing_files));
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
        trigger_recommended_action(app, ctx, &cmd);
    }
}

fn render_dashboard_cards(ui: &mut egui::Ui, report: &CheckReport) {
    ui.columns(3, |cols| {
        // Card 1: Library totals
        egui::Frame::group(cols[0].style()).show(&mut cols[0], |ui| {
            ui.small("ライブラリ規模");
            ui.heading(format!("{} アセット", report.total_assets));
            ui.label(format!("ユニークファイル: {} 件", report.total_contents));
            ui.label(format!("総容量: {}", human_bytes(report.total_bytes)));
            ui.small(format!("DB: {}", report.db_path));
        });

        // Card 2: Backup coverage
        egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
            ui.small("バックアップ達成率");
            let pct = report.backed_up_percent;
            let color = if report.unbacked_contents == 0 {
                COLOR_OK
            } else if pct >= 95.0 {
                egui::Color32::from_rgb(70, 150, 220)
            } else {
                COLOR_WARN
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
                ui.colored_label(COLOR_OK, "未バックアップ: 0 件");
            } else {
                ui.colored_label(
                    COLOR_WARN,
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
                ui.colored_label(COLOR_OK, egui::RichText::new("異常なし").heading());
            } else {
                ui.colored_label(COLOR_WARN, egui::RichText::new("確認項目あり").heading());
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

pub(crate) fn trigger_recommended_action(app: &mut WingUiApp, ctx: &egui::Context, cmd: &str) {
    if cmd.starts_with("wingpv backup") {
        app.view = ActiveView::Backup;
        let args = build_backup_args(&app.config_path, &app.backup_params, true);
        let key = format!("backup|{}", args.join("\x1f"));
        app.run_cli(ctx, args, Some(key));
    } else if cmd.contains("--unbacked") {
        app.view = ActiveView::FindExport;
        app.find_params = FindParams {
            unbacked: true,
            limit: "100".to_string(),
            ..Default::default()
        };
        let args = build_find_args(&app.config_path, &app.find_params, None);
        app.run_cli(ctx, args, None);
    } else if cmd.contains("--presence missing") {
        app.view = ActiveView::FindExport;
        app.find_params = FindParams {
            presence: "missing".to_string(),
            limit: "100".to_string(),
            ..Default::default()
        };
        let args = build_find_args(&app.config_path, &app.find_params, None);
        app.run_cli(ctx, args, None);
    } else if cmd.contains("journal --state failed") {
        app.view = ActiveView::Expert;
        app.journal_params = JournalParams {
            state: "failed".to_string(),
            ..Default::default()
        };
        let args = build_journal_args(&app.config_path, false, &app.journal_params);
        app.run_cli(ctx, args, None);
    } else if cmd.starts_with("wingpv journal --recover") || cmd.starts_with("wingpv recover") {
        app.view = ActiveView::Organize;
        app.organize_section = OrganizeSection::RecoverJournal;
        let args = build_recover_args(&app.config_path, &app.recover_params, true);
        let key = format!("recover|{}", args.join("\x1f"));
        app.run_cli(ctx, args, Some(key));
    } else if cmd.contains("journal --incomplete") {
        app.view = ActiveView::Expert;
        app.journal_params = JournalParams {
            incomplete: true,
            ..Default::default()
        };
        let args = build_journal_args(&app.config_path, false, &app.journal_params);
        app.run_cli(ctx, args, None);
    } else if cmd.contains("stats --coverage") || cmd.contains("stats storage --coverage") {
        app.view = ActiveView::Expert;
        app.stats_params.category = StatsCategoryUi::Storage;
        app.stats_params.storage.coverage = true;
        let args = build_stats_args(&app.config_path, false, &app.stats_params);
        app.run_cli(ctx, args, None);
    }
}
