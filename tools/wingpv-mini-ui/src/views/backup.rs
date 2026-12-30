use eframe::egui;
use wing_photovault_core::model::{AccessMode, BackupMode, StorageTier};

use crate::app::WingUiApp;
use crate::check_model::human_bytes;
use crate::runner::build_backup_args;
use crate::ui_common::{
    render_runner_output, StepClick, COLOR_INFO, COLOR_MUTED, COLOR_OK, COLOR_WARN,
};

pub(crate) fn render_backup_view(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    ui.heading("バックアップ同期");
    ui.colored_label(
        COLOR_INFO,
        "※ 書き込み許可済みの Managed Backup 先へ、未バックアップの写真だけを検証コピーします。External（読み取り専用）バックアップには一切書き込みません。",
    );
    ui.add_space(6.0);

    let managed_backups: Vec<(String, String, Option<bool>)> = app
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
            let online = app.storage_probe.status(&s.root);
            (s.id.clone(), format!("{} ({})", s.id, s.root), online)
        })
        .collect();

    let external_backups: Vec<String> = app
        .draft
        .storages
        .iter()
        .filter(|s| s.backup_mode == BackupMode::External)
        .map(|s| format!("{} ({})", s.id, s.root))
        .collect();

    if let Some(report) = app.check_fetcher.snapshot().report {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            if report.unbacked_contents == 0 {
                ui.colored_label(
                    COLOR_OK,
                    "現在の状態: 未バックアップは 0 件です（すべてバックアップ済み）",
                );
            } else {
                ui.colored_label(
                    COLOR_WARN,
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
                        Some(true) => (format!("● {id} (接続中)"), COLOR_OK),
                        Some(false) => (
                            format!("○ {id} (未接続)"),
                            egui::Color32::from_rgb(170, 135, 50),
                        ),
                        None => (format!("… {id} (確認中)"), COLOR_MUTED),
                    };
                    ui.colored_label(color, badge);
                }
                if ui.small_button("再確認").clicked() {
                    app.probe_configured_storages(ctx, true);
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

        let all_ids = app.all_storage_ids();
        egui::Grid::new("backup_grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("同期先 (--to):");
                let to_label = if app.backup_params.to_storage.trim().is_empty() {
                    if app.backup_params.advanced_mode {
                        "(1 つ選択してください)"
                    } else {
                        "すべて（オンラインの Managed Backup 全件）"
                    }
                } else {
                    app.backup_params.to_storage.as_str()
                };
                egui::ComboBox::from_id_salt("backup_to_combo")
                    .selected_text(to_label)
                    .width(340.0)
                    .show_ui(ui, |ui| {
                        if !app.backup_params.advanced_mode {
                            ui.selectable_value(
                                &mut app.backup_params.to_storage,
                                String::new(),
                                "すべて（オンラインの Managed Backup 全件）",
                            );
                        }
                        for (id, lbl, _) in &managed_backups {
                            ui.selectable_value(
                                &mut app.backup_params.to_storage,
                                id.clone(),
                                lbl,
                            );
                        }
                    });
                ui.end_row();

                ui.label("同期元 (--from / 任意):");
                let from_label = if app.backup_params.from_storage.trim().is_empty() {
                    "すべて（オンラインの全ストレージ）"
                } else {
                    app.backup_params.from_storage.as_str()
                };
                egui::ComboBox::from_id_salt("backup_from_combo")
                    .selected_text(from_label)
                    .width(340.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut app.backup_params.from_storage,
                            String::new(),
                            "すべて（オンラインの全ストレージ）",
                        );
                        for id in &all_ids {
                            ui.selectable_value(
                                &mut app.backup_params.from_storage,
                                id.clone(),
                                id,
                            );
                        }
                    });
                ui.end_row();
            });

        ui.add_space(4.0);
        ui.collapsing(
            "詳細オプション（単一同期先・件数制限・クールダウン・サイドカー）",
            |ui| {
                ui.checkbox(
                    &mut app.backup_params.advanced_mode,
                    "詳細オプションを有効にする (--limit / --cooldown / --no-sidecars)",
                );
                ui.add_enabled_ui(app.backup_params.advanced_mode, |ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut app.backup_params.include_sidecars,
                            "サイドカー (.xmp/.thm) も同期",
                        );
                        ui.label("最大件数:");
                        ui.add(
                            egui::TextEdit::singleline(&mut app.backup_params.limit)
                                .desired_width(70.0)
                                .hint_text("無制限"),
                        );
                        ui.label("クールダウン: 毎");
                        ui.add(
                            egui::DragValue::new(&mut app.backup_params.cooldown_every)
                                .range(0..=50_000),
                        );
                        ui.label("件ごとに");
                        ui.add(
                            egui::DragValue::new(&mut app.backup_params.cooldown_secs)
                                .range(0..=300),
                        );
                        ui.label("秒");
                    });
                });
            },
        );

        ui.add_space(6.0);
        ui.checkbox(
            &mut app.backup_bg,
            "本番実行をバックグラウンドで投入 (-b / プレビューはフォアグラウンド)",
        );

        ui.add_space(4.0);
        let can_preview = !managed_backups.is_empty()
            && (!app.backup_params.advanced_mode
                || !app.backup_params.to_storage.trim().is_empty());
        let preview_args = build_backup_args(&app.config_path, &app.backup_params, true);
        let preview_key = format!("backup|{}", preview_args.join("\x1f"));

        match app.render_two_step_controls(
            ui,
            &preview_key,
            can_preview,
            "1. バックアップ予定をプレビュー (--dry-run)",
            "2. バックアップを実行",
            "プレビュー内容を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(preview_key)),
            StepClick::Execute => {
                let exec_args = build_backup_args(&app.config_path, &app.backup_params, false);
                if app.backup_bg {
                    app.run_cli_background(ctx, exec_args);
                } else {
                    app.run_cli(ctx, exec_args, None);
                }
            }
            StepClick::None => {}
        }
    });

    ui.separator();
    render_runner_output(ui, &app.runner);
}
