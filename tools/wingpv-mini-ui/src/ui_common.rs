use eframe::egui;
use wing_photovault_core::model::MediaType;

use crate::runner::CommandRunner;

pub(crate) const COLOR_OK: egui::Color32 = egui::Color32::from_rgb(40, 165, 85);
pub(crate) const COLOR_WARN: egui::Color32 = egui::Color32::from_rgb(215, 130, 40);
pub(crate) const COLOR_ERR: egui::Color32 = egui::Color32::from_rgb(215, 70, 70);
pub(crate) const COLOR_INFO: egui::Color32 = egui::Color32::from_rgb(70, 145, 215);
pub(crate) const COLOR_MUTED: egui::Color32 = egui::Color32::from_rgb(130, 145, 165);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepClick {
    None,
    Preview,
    Execute,
}

/// Reusable 2-step "Preview (dry-run) -> Confirm -> Execute" safety panel.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_two_step_controls(
    ui: &mut egui::Ui,
    running: bool,
    preview_ok: bool,
    confirmed_preview_key: &mut Option<String>,
    preview_key: &str,
    can_preview: bool,
    preview_label: &str,
    execute_label: &str,
    confirm_label: &str,
) -> StepClick {
    let mut clicked = StepClick::None;

    // If preview is no longer valid for current parameters, reset checkbox automatically
    if !preview_ok && confirmed_preview_key.as_deref() == Some(preview_key) {
        *confirmed_preview_key = None;
    }

    ui.horizontal_wrapped(|ui| {
        ui.add_enabled_ui(!running && can_preview, |ui| {
            if ui.button(preview_label).clicked() {
                *confirmed_preview_key = None;
                clicked = StepClick::Preview;
            }
        });

        ui.separator();

        if preview_ok {
            let mut checked = confirmed_preview_key.as_deref() == Some(preview_key);
            if ui.checkbox(&mut checked, confirm_label).changed() {
                *confirmed_preview_key = if checked {
                    Some(preview_key.to_string())
                } else {
                    None
                };
            }
            ui.add_enabled_ui(!running && checked, |ui| {
                let btn = egui::Button::new(egui::RichText::new(execute_label).strong()).fill(
                    if checked {
                        egui::Color32::from_rgb(35, 125, 75)
                    } else {
                        ui.visuals().widgets.inactive.weak_bg_fill
                    },
                );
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

/// Shared DB path input with "select existing DB" and "new DB path" file dialogs.
pub(crate) fn render_db_path_picker(ui: &mut egui::Ui, db_path: &mut String) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        changed |= ui
            .add(egui::TextEdit::singleline(db_path).desired_width(300.0))
            .changed();
        if ui.button("既存 DB を選択...").clicked() {
            if let Some(p) = rfd::FileDialog::new()
                .add_filter("SQLite DB", &["db", "sqlite", "sqlite3"])
                .pick_file()
            {
                *db_path = p.to_string_lossy().into_owned();
                changed = true;
            }
        }
        if ui.button("新規作成先...").clicked() {
            if let Some(p) = rfd::FileDialog::new()
                .add_filter("SQLite DB", &["db"])
                .set_file_name("wing-photovault.db")
                .save_file()
            {
                *db_path = p.to_string_lossy().into_owned();
                changed = true;
            }
        }
    });
    changed
}

/// Shared single-line path input paired with a folder picker button.
pub(crate) fn render_folder_picker_inline(
    ui: &mut egui::Ui,
    value: &mut String,
    width: f32,
    hint: &str,
    button_label: &str,
    small_button: bool,
) -> bool {
    let mut changed = false;
    let mut edit = egui::TextEdit::singleline(value).desired_width(width);
    if !hint.is_empty() {
        edit = edit.hint_text(hint);
    }
    changed |= ui.add(edit).changed();
    let clicked = if small_button {
        ui.small_button(button_label).clicked()
    } else {
        ui.button(button_label).clicked()
    };
    if clicked {
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
            *value = dir.to_string_lossy().into_owned();
            changed = true;
        }
    }
    changed
}

/// Shared media type selector ComboBox used in both Setup Wizard and Advanced Editor.
pub(crate) fn render_media_type_combo(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    media: &mut MediaType,
) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(media.as_str())
        .width(85.0)
        .show_ui(ui, |ui| {
            for m in [
                MediaType::Nvme,
                MediaType::Ssd,
                MediaType::Hdd,
                MediaType::Nas,
                MediaType::Removable,
            ] {
                changed |= ui.selectable_value(media, m, m.as_str()).changed();
            }
        });
    changed
}

/// Shared CLI execution status bar and stdout/stderr output viewer.
pub(crate) fn render_runner_output(ui: &mut egui::Ui, runner: &CommandRunner) {
    let snap = runner.snapshot();

    ui.horizontal(|ui| {
        if snap.running {
            ui.spinner();
            ui.strong("実行中...");
            if snap.active_job_id.is_some() {
                ui.add_enabled_ui(!snap.pause_requested && !snap.cooperative_cancel_requested, |ui| {
                    if ui.button("一時停止 (Pause)").clicked() {
                        runner.pause(ui.ctx());
                    }
                });
                if snap.cooperative_cancel_requested {
                    ui.colored_label(COLOR_WARN, "協調中断を待機中...");
                    if ui.button("強制終了 (Force Kill)").clicked() {
                        runner.force_kill();
                    }
                } else if ui.button("安全に中断 (Cancel)").clicked() {
                    runner.cancel(ui.ctx());
                }
            } else if ui.button("中断 (Cancel)").clicked() {
                runner.cancel(ui.ctx());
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
                COLOR_OK
            } else {
                COLOR_ERR
            };
            ui.colored_label(color, egui::RichText::new(format!("結果: {st}")).strong());
            if snap.preview_key.is_some() && snap.exit_code == Some(0) {
                ui.colored_label(
                    COLOR_INFO,
                    "（プレビュー完了 — 内容を確認して上の実行ボタンを押せます）",
                );
            }
            if ui.small_button("出力クリア").clicked() {
                runner.clear();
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
