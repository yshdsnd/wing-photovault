use eframe::egui;

use crate::app::WingUiApp;
use crate::runner::{build_find_args, FindParams};
use crate::ui_common::{render_folder_picker_inline, render_runner_output, StepClick};

pub(crate) fn render_find_export_view(
    app: &mut WingUiApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
) {
    let running = app.runner.is_running();
    ui.heading("写真の検索・書き出し (find)");
    ui.add_space(4.0);

    egui::Frame::group(ui.style()).show(ui, |ui| {
        egui::Grid::new("find_filters_grid")
            .num_columns(4)
            .spacing([10.0, 5.0])
            .show(ui, |ui| {
                ui.label("ストレージ:");
                ui.add(
                    egui::TextEdit::singleline(&mut app.find_params.storage)
                        .desired_width(170.0)
                        .hint_text("空で全体"),
                );
                ui.label("形式 (cr3/jpeg等):");
                ui.add(
                    egui::TextEdit::singleline(&mut app.find_params.ext_format)
                        .desired_width(140.0),
                );
                ui.end_row();

                ui.label("カメラ:");
                ui.add(
                    egui::TextEdit::singleline(&mut app.find_params.camera)
                        .desired_width(170.0)
                        .hint_text("例: R5"),
                );
                ui.label("レンズ:");
                ui.add(
                    egui::TextEdit::singleline(&mut app.find_params.lens)
                        .desired_width(170.0)
                        .hint_text("例: 100-500"),
                );
                ui.end_row();

                ui.label("撮影日 (開始〜終了):");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut app.find_params.from)
                            .desired_width(82.0)
                            .hint_text("YYYY-MM-DD"),
                    );
                    ui.label("〜");
                    ui.add(
                        egui::TextEdit::singleline(&mut app.find_params.to)
                            .desired_width(82.0)
                            .hint_text("YYYY-MM-DD"),
                    );
                });
                ui.label("パス部分一致:");
                ui.add(
                    egui::TextEdit::singleline(&mut app.find_params.path_contains)
                        .desired_width(170.0)
                        .hint_text("例: 2025_05"),
                );
                ui.end_row();

                ui.label("焦点距離 (mm) / 最小ISO:");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut app.find_params.min_focal)
                            .desired_width(48.0)
                            .hint_text("min"),
                    );
                    ui.label("〜");
                    ui.add(
                        egui::TextEdit::singleline(&mut app.find_params.max_focal)
                            .desired_width(48.0)
                            .hint_text("max"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut app.find_params.min_iso)
                            .desired_width(54.0)
                            .hint_text("ISO"),
                    );
                });
                ui.label("状態 / 役割 / 件数:");
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("find_presence")
                        .selected_text(&app.find_params.presence)
                        .width(82.0)
                        .show_ui(ui, |ui| {
                            for p in ["present", "missing", "corrupted", "all"] {
                                ui.selectable_value(
                                    &mut app.find_params.presence,
                                    p.to_string(),
                                    p,
                                );
                            }
                        });
                    egui::ComboBox::from_id_salt("find_role")
                        .selected_text(if app.find_params.role.is_empty() {
                            "全役割"
                        } else {
                            app.find_params.role.as_str()
                        })
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut app.find_params.role,
                                String::new(),
                                "全役割",
                            );
                            for r in ["original", "backup", "exported", "sidecar"] {
                                ui.selectable_value(
                                    &mut app.find_params.role,
                                    r.to_string(),
                                    r,
                                );
                            }
                        });
                    ui.add(
                        egui::TextEdit::singleline(&mut app.find_params.limit).desired_width(48.0),
                    );
                });
                ui.end_row();
            });

        ui.horizontal(|ui| {
            ui.checkbox(&mut app.find_params.unbacked, "未バックアップのみ (--unbacked)");
            ui.checkbox(&mut app.find_params.json_output, "JSON 出力");
            ui.separator();
            ui.add_enabled_ui(!running, |ui| {
                if ui.button("検索する（読み取り専用）").clicked() {
                    let args = build_find_args(&app.config_path, &app.find_params, None);
                    app.run_cli(ctx, args, None);
                }
                if ui.small_button("条件クリア").clicked() {
                    app.find_params = FindParams::default();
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
            render_folder_picker_inline(
                ui,
                &mut app.find_params.copy_to,
                300.0,
                "作業用 SSD 等のコピー先を指定",
                "選択...",
                false,
            );
            ui.checkbox(
                &mut app.find_params.with_companions,
                "ペア RAW/JPEG・XMP を同梱",
            );
            ui.checkbox(&mut app.find_params.flat, "フラット配置 (--flat)");
        });

        ui.add_space(4.0);
        let can_copy = !app.find_params.copy_to.trim().is_empty();
        let preview_args = build_find_args(&app.config_path, &app.find_params, Some(true));
        let preview_key = format!("find_copy|{}", preview_args.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &preview_key,
            can_copy,
            "1. コピー予定をプレビュー (--dry-run)",
            "2. コピーを実行",
            "コピー予定を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(preview_key)),
            StepClick::Execute => {
                let exec_args = build_find_args(&app.config_path, &app.find_params, Some(false));
                app.run_cli(ctx, exec_args, None);
            }
            StepClick::None => {}
        }
    });

    ui.separator();
    render_runner_output(ui, &app.runner);
}
