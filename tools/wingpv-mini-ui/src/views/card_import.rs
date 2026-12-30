use eframe::egui;
use wing_photovault_core::model::{AccessMode, BackupMode, StorageTier};

use crate::app::WingUiApp;
use crate::runner::build_import_args;
use crate::ui_common::{
    render_folder_picker_inline, render_runner_output, StepClick, COLOR_INFO, COLOR_WARN,
};

pub(crate) fn render_card_import_view(
    app: &mut WingUiApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
) {
    ui.heading("カード取り込み（SD / CFexpress）");
    ui.colored_label(
        COLOR_INFO,
        "※ カードは完全に読み取り専用として扱います（カード内の写真は削除しません）。既に取り込み済みの写真はハッシュ照合で自動スキップされます。",
    );
    ui.add_space(6.0);

    let writable_storages: Vec<(String, String)> = app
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
                    render_folder_picker_inline(
                        ui,
                        &mut app.import_params.source_dir,
                        360.0,
                        r"例: L:\DCIM",
                        "カード選択...",
                        false,
                    );
                });
                ui.end_row();

                ui.label("取り込み先ストレージ:");
                let selected_label = if app.import_params.dst_storage_id.trim().is_empty() {
                    if app.import_params.advanced_mode {
                        "(選択してください)"
                    } else {
                        "自動選択（最優先のオンライン hot ストレージ）"
                    }
                } else {
                    writable_storages
                        .iter()
                        .find(|(id, _)| *id == app.import_params.dst_storage_id)
                        .map(|(_, lbl)| lbl.as_str())
                        .unwrap_or(app.import_params.dst_storage_id.as_str())
                };
                egui::ComboBox::from_id_salt("import_dst_storage")
                    .selected_text(selected_label)
                    .width(360.0)
                    .show_ui(ui, |ui| {
                        if !app.import_params.advanced_mode {
                            ui.selectable_value(
                                &mut app.import_params.dst_storage_id,
                                String::new(),
                                "自動選択（最優先のオンライン hot ストレージ）",
                            );
                        }
                        for (id, label) in &writable_storages {
                            ui.selectable_value(
                                &mut app.import_params.dst_storage_id,
                                id.clone(),
                                label,
                            );
                        }
                    });
                ui.end_row();

                ui.label("イベント名サフィックス (任意):");
                ui.add(
                    egui::TextEdit::singleline(&mut app.import_params.subdir)
                        .desired_width(220.0)
                        .hint_text("例: haneda → 2026_08_15_haneda"),
                );
                ui.end_row();
            });

        ui.add_space(4.0);
        ui.collapsing("詳細オプション（日付レイアウト・カメラフォルダ・サイドカー）", |ui| {
            ui.checkbox(
                &mut app.import_params.advanced_mode,
                "詳細オプションを有効にする (--layout / --no-camera-dir / --no-sidecars)",
            );
            ui.add_enabled_ui(app.import_params.advanced_mode, |ui| {
                ui.horizontal(|ui| {
                    ui.label("日付フォルダ形式:");
                    egui::ComboBox::from_id_salt("import_date_layout")
                        .selected_text(&app.import_params.date_layout)
                        .width(190.0)
                        .show_ui(ui, |ui| {
                            for opt in [
                                "YYYY/YYYY_MM_DD",
                                "YYYY/MM/YYYY_MM_DD",
                                "YYYY-MM-DD",
                                "flat",
                            ] {
                                ui.selectable_value(
                                    &mut app.import_params.date_layout,
                                    opt.to_string(),
                                    opt,
                                );
                            }
                        });
                    ui.checkbox(
                        &mut app.import_params.preserve_camera_dir,
                        "カメラフォルダ維持 (100EOSR5等)",
                    );
                    ui.checkbox(
                        &mut app.import_params.include_sidecars,
                        "サイドカー (.xmp/.thm) も取り込む",
                    );
                });
            });
        });

        ui.add_space(6.0);
        ui.checkbox(
            &mut app.import_bg,
            "本番実行をバックグラウンドで投入 (-b / プレビューはフォアグラウンド)",
        );
        if app.import_bg {
            ui.colored_label(
                COLOR_WARN,
                "※ バックグラウンド取り込み中はジョブ完了まで SD / CFexpress カードを抜かないでください。",
            );
        }

        ui.add_space(4.0);
        let can_preview = !app.import_params.source_dir.trim().is_empty()
            && (!app.import_params.advanced_mode
                || !app.import_params.dst_storage_id.trim().is_empty());
        let preview_args = build_import_args(&app.config_path, &app.import_params, true);
        let preview_key = format!("import|{}", preview_args.join("\x1f"));

        match app.render_two_step_controls(
            ui,
            &preview_key,
            can_preview,
            "1. 取り込み予定をプレビュー (--dry-run)",
            "2. 取り込みを実行",
            "プレビュー内容を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(preview_key)),
            StepClick::Execute => {
                let exec_args = build_import_args(&app.config_path, &app.import_params, false);
                if app.import_bg {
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
