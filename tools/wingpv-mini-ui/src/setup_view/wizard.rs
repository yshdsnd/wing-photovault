use eframe::egui;
use wing_photovault_core::config_edit::StoragePurpose;
use wing_photovault_core::model::{BackupMode, MediaType};

use crate::check_model::StorageProbe;
use crate::config_model::{AddStorageWizard, ConfigDraft, StorageDraft};
use crate::ui_common::{render_db_path_picker, render_media_type_combo, COLOR_MUTED};

use super::SetupViewState;

pub(super) fn render_wizard_mode(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    state: &mut SetupViewState,
    draft: &mut ConfigDraft,
    storage_probe: &StorageProbe,
    status_banner: &mut Option<(bool, String)>,
) -> (bool, bool) {
    let mut changed = false;
    let mut recheck_requested = false;

    // Step 1: Host & DB
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("ステップ 1: この PC とデータベースの基本設定");
        ui.add_space(4.0);
        egui::Grid::new("wizard_host_grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("PC の識別 ID (host.id):");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut draft.host_id)
                            .desired_width(240.0)
                            .hint_text("例: ikaros"),
                    )
                    .changed();
                ui.end_row();

                ui.label("PC の表示名 (host.name):");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut draft.host_name)
                            .desired_width(240.0)
                            .hint_text("例: Main Windows PC"),
                    )
                    .changed();
                ui.end_row();

                ui.label("インデックス DB の保存先 (ローカル SSD 推奨):");
                changed |= render_db_path_picker(ui, &mut draft.db_path);
                ui.end_row();

                ui.label("CLI 表示言語 (general.lang):");
                ui.horizontal(|ui| {
                    for (val, label) in [
                        ("auto", "自動 (auto)"),
                        ("ja", "日本語 (ja)"),
                        ("en", "English (en)"),
                    ] {
                        changed |= ui
                            .selectable_value(&mut draft.lang, val.to_string(), label)
                            .changed();
                    }
                });
                ui.end_row();
            });
    });

    ui.add_space(8.0);

    // Step 2: Add Storage Wizard
    let (drives_loading, drives_initialized, detected_drives) = state.drive_probe.snapshot();
    if !drives_initialized && !drives_loading {
        state.drive_probe.refresh(ctx.clone());
    }

    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.strong("ステップ 2: 写真フォルダ / バックアップ先を追加");
            ui.add_enabled_ui(!drives_loading, |ui| {
                if ui.small_button("ドライブ再検出").clicked() {
                    state.drive_probe.refresh(ctx.clone());
                }
            });
            if drives_loading {
                ui.spinner();
                ui.small("検出中...");
            }
        });
        ui.small("検出されたドライブをクリックするか、フォルダ選択／NAS の UNC パス（例: \\\\eagle.local\\yoshi\\Pictures）を入力してください。");
        ui.add_space(4.0);

        if !detected_drives.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label("検出ドライブ:");
                for drv in &detected_drives {
                    if ui.button(&drv.label).clicked() {
                        state.wizard.set_root_and_infer_media(&drv.path);
                    }
                }
            });
            ui.add_space(4.0);
        }

        let existing_ids = draft.existing_storage_ids();
        egui::Grid::new("wizard_add_storage_grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("フォルダ / ルートパス:");
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut state.wizard.root)
                            .desired_width(360.0)
                            .hint_text(r"例: J:\Pictures または \\eagle.local\yoshi\Pictures"),
                    );
                    if resp.changed() {
                        let p = std::path::Path::new(state.wizard.root.trim());
                        if wing_photovault_core::platform::looks_like_network_path(p) {
                            state.wizard.media = MediaType::Nas;
                        }
                    }
                    if ui.button("フォルダ選択...").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            state.wizard.set_root_and_infer_media(&dir);
                        }
                    }
                });
                ui.end_row();

                ui.label("この場所の用途:");
                egui::ComboBox::from_id_salt("wizard_purpose")
                    .selected_text(state.wizard.purpose.label_ja())
                    .width(420.0)
                    .show_ui(ui, |ui| {
                        for p in StoragePurpose::ALL {
                            ui.selectable_value(&mut state.wizard.purpose, p, p.label_ja());
                        }
                    });
                ui.end_row();

                ui.label("メディア種別:");
                ui.horizontal(|ui| {
                    for (m, label) in [
                        (MediaType::Nvme, "NVMe SSD"),
                        (MediaType::Ssd, "SATA SSD"),
                        (MediaType::Hdd, "HDD"),
                        (MediaType::Nas, "NAS"),
                        (MediaType::Removable, "USB 外付け"),
                    ] {
                        ui.selectable_value(&mut state.wizard.media, m, label);
                    }
                });
                ui.end_row();

                let suggested_id = state.wizard.preview_id(&existing_ids);
                ui.label("ストレージ ID (省略で自動):");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.wizard.custom_id)
                            .desired_width(180.0)
                            .hint_text(&suggested_id),
                    );
                    ui.small(format!("自動提案: {suggested_id}"));
                });
                ui.end_row();

                let suggested_domain = state.wizard.preview_domain(&draft.host_id);
                ui.label("障害ドメイン (省略で自動):");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.wizard.custom_domain)
                            .desired_width(180.0)
                            .hint_text(&suggested_domain),
                    );
                    if state.wizard.media == MediaType::Nas {
                        ui.label("NAS 並列度 (任意):");
                        ui.add(
                            egui::TextEdit::singleline(&mut state.wizard.io_workers_text)
                                .desired_width(50.0)
                                .hint_text("auto"),
                        );
                    }
                });
                ui.end_row();
            });

        ui.add_space(6.0);
        let root_non_empty = !state.wizard.root.trim().is_empty();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(root_non_empty, |ui| {
                if ui.button("＋ このストレージを一覧に追加").clicked() {
                    let new_st =
                        StorageDraft::from_wizard(&draft.host_id, &state.wizard, &existing_ids);
                    if existing_ids.iter().any(|id| id == &new_st.id) {
                        *status_banner = Some((
                            false,
                            format!(
                                "ID '{}' は既に登録されています。別の ID を指定してください。",
                                new_st.id
                            ),
                        ));
                    } else {
                        let added_id = new_st.id.clone();
                        draft.storages.push(new_st);
                        state.wizard = AddStorageWizard::default();
                        changed = true;
                        *status_banner = Some((
                            true,
                            format!(
                                "ストレージ '{added_id}' を追加しました（下のボタンで保存してください）。"
                            ),
                        ));
                    }
                }
            });
            if state.wizard.purpose == StoragePurpose::ExternalBackup {
                ui.colored_label(
                    egui::Color32::from_rgb(70, 140, 210),
                    "※ 外部管理バックアップは自動で read_only（読み取り専用）に保護されます。",
                );
            }
        });
    });

    ui.add_space(8.0);

    // Step 3: Registered Storages Summary
    ui.horizontal(|ui| {
        ui.strong(format!(
            "ステップ 3: 登録済みストレージ一覧 ({} 件)",
            draft.storages.len()
        ));
        if ui.small_button("接続状態を再確認").clicked() {
            recheck_requested = true;
        }
    });
    ui.small("※ ここでの「除外」は設定ファイルから外すだけで、写真ファイルや DB の記録は一切削除されません。");
    ui.add_space(4.0);

    if draft.storages.is_empty() {
        ui.colored_label(
            egui::Color32::from_rgb(200, 140, 40),
            "まだストレージが登録されていません。上の「ステップ 2」から 1 つ以上追加してください。",
        );
    }

    let mut remove_idx = None;
    for (idx, st) in draft.storages.iter_mut().enumerate() {
        let checking = storage_probe.is_checking(&st.root);
        let online_opt = storage_probe.status(&st.root);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                match (checking, online_opt) {
                    (true, _) | (false, None) => {
                        ui.colored_label(COLOR_MUTED, "[確認中...]");
                    }
                    (false, Some(true)) => {
                        ui.colored_label(egui::Color32::from_rgb(40, 160, 80), "[接続中]");
                    }
                    (false, Some(false)) => {
                        ui.colored_label(egui::Color32::from_rgb(160, 130, 60), "[未接続]");
                    }
                }
                ui.strong(&st.id);
                ui.label(format!("({})", st.root));

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("除外").clicked() {
                        remove_idx = Some(idx);
                    }
                });
            });

            ui.horizontal(|ui| {
                let mut current_purpose = st.purpose();
                ui.label("用途:");
                egui::ComboBox::from_id_salt(format!("wiz_row_purpose_{idx}"))
                    .selected_text(current_purpose.label_ja())
                    .width(340.0)
                    .show_ui(ui, |ui| {
                        for p in StoragePurpose::ALL {
                            if ui
                                .selectable_value(&mut current_purpose, p, p.label_ja())
                                .changed()
                            {
                                st.apply_purpose(p);
                                changed = true;
                            }
                        }
                    });

                ui.label("メディア:");
                changed |= render_media_type_combo(ui, format!("wiz_row_media_{idx}"), &mut st.media);

                if st.backup_mode == BackupMode::External {
                    ui.colored_label(
                        egui::Color32::from_rgb(70, 140, 210),
                        "読み取り専用保護",
                    );
                }
            });
        });
    }

    if let Some(idx) = remove_idx {
        draft.storages.remove(idx);
        changed = true;
    }

    (changed, recheck_requested)
}
