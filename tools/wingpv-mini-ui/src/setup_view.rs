mod advanced;
mod wizard;

use eframe::egui;

use crate::check_model::{DriveProbe, StorageProbe};
use crate::config_model::{AddStorageWizard, ConfigDraft};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupMode {
    #[default]
    Wizard,
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupAction {
    None,
    Save,
    SaveAndInit,
    RecheckStorages,
}

#[derive(Default)]
pub struct SetupViewState {
    pub mode: SetupMode,
    pub wizard: AddStorageWizard,
    pub drive_probe: DriveProbe,
    pub show_toml_preview: bool,
}

/// Render the Setup Wizard & Advanced Config Editor screen.
/// Returns `(draft_changed, requested_action)`.
pub fn render_setup_screen(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    state: &mut SetupViewState,
    draft: &mut ConfigDraft,
    storage_probe: &StorageProbe,
    config_exists: bool,
    status_banner: &mut Option<(bool, String)>,
) -> (bool, SetupAction) {
    let mut changed = false;
    let mut action = SetupAction::None;

    ui.horizontal(|ui| {
        ui.heading("設定・初回ウィザード");
        ui.separator();
        ui.selectable_value(
            &mut state.mode,
            SetupMode::Wizard,
            "かんたんウィザード（推奨・コメント保持）",
        );
        ui.selectable_value(
            &mut state.mode,
            SetupMode::Advanced,
            "詳細エディタ（全設定・レンズ辞書）",
        );
    });

    if !config_exists {
        ui.add_space(4.0);
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgba_unmultiplied(40, 110, 180, 28))
            .show(ui, |ui| {
                ui.strong("初回セットアップモード");
                ui.label("まだ設定ファイル（wing-photovault.toml）がありません。下のドライブ候補から写真フォルダを選んで用途を指定し、「保存して DB 初期化」を押すと使い始められます。");
            });
    }

    ui.add_space(6.0);

    egui::ScrollArea::vertical().show(ui, |ui| {
        match state.mode {
            SetupMode::Wizard => {
                let (wiz_changed, recheck) =
                    wizard::render_wizard_mode(ctx, ui, state, draft, storage_probe, status_banner);
                changed |= wiz_changed;
                if recheck {
                    action = SetupAction::RecheckStorages;
                }
            }
            SetupMode::Advanced => {
                changed |= advanced::render_advanced_mode(ui, draft);
            }
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);

        // Save & preview footer
        let validation = draft.validate();
        ui.horizontal(|ui| {
            let save_enabled = validation.is_ok();
            ui.add_enabled_ui(save_enabled, |ui| {
                let save_label = if draft.advanced_sections_dirty {
                    "設定を保存（.bak 自動作成）"
                } else {
                    "コメント保持で安全に保存（.bak 自動作成）"
                };
                if ui.button(save_label).clicked() {
                    action = SetupAction::Save;
                }
                if ui.button("保存して DB 初期化 (wingpv db init)").clicked() {
                    action = SetupAction::SaveAndInit;
                }
            });

            ui.separator();
            ui.checkbox(&mut state.show_toml_preview, "生成される TOML をプレビュー");
            if ui.button("TOML をコピー").clicked() {
                match draft.to_toml_string() {
                    Ok(txt) => {
                        ui.ctx().copy_text(txt);
                        *status_banner =
                            Some((true, "生成 TOML をクリップボードにコピーしました".into()));
                    }
                    Err(err) => {
                        *status_banner = Some((false, err));
                    }
                }
            }
        });

        match &validation {
            Ok(()) => {
                ui.colored_label(
                    egui::Color32::from_rgb(40, 160, 80),
                    "設定チェック: OK（Fail Closed 安全ルールに適合しています）",
                );
            }
            Err(err) => {
                ui.colored_label(
                    egui::Color32::from_rgb(210, 60, 60),
                    format!("設定エラー: {err}"),
                );
            }
        }

        if state.show_toml_preview {
            ui.add_space(4.0);
            let preview = match draft.to_toml_string() {
                Ok(txt) => txt,
                Err(err) => format!("# 検証エラーのため生成できません:\n# {err}"),
            };
            let mut preview_view: &str = preview.as_str();
            ui.add(
                egui::TextEdit::multiline(&mut preview_view)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(14)
                    .desired_width(f32::INFINITY),
            );
        }
    });

    (changed, action)
}
