use eframe::egui;
use wing_photovault_core::config::ExifBackend;
use wing_photovault_core::config_edit::StoragePurpose;
use wing_photovault_core::model::{AccessMode, BackupMode, HashAlgorithm, MediaType, StorageTier};

use crate::check_model::{DriveProbe, StorageProbe};
use crate::config_model::{AddStorageWizard, ConfigDraft, LensAliasRow, StorageDraft};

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
                    render_wizard_mode(ctx, ui, state, draft, storage_probe, status_banner);
                changed |= wiz_changed;
                if recheck {
                    action = SetupAction::RecheckStorages;
                }
            }
            SetupMode::Advanced => {
                changed |= render_advanced_mode(ui, draft);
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

fn render_wizard_mode(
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
                ui.horizontal(|ui| {
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut draft.db_path).desired_width(300.0))
                        .changed();
                    if ui.button("既存 DB を選択...").clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .add_filter("SQLite DB", &["db", "sqlite", "sqlite3"])
                            .pick_file()
                        {
                            draft.db_path = p.to_string_lossy().into_owned();
                            changed = true;
                        }
                    }
                    if ui.button("新規作成先...").clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .add_filter("SQLite DB", &["db"])
                            .set_file_name("wing-photovault.db")
                            .save_file()
                        {
                            draft.db_path = p.to_string_lossy().into_owned();
                            changed = true;
                        }
                    }
                });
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
                            format!("ID '{}' は既に登録されています。別の ID を指定してください。", new_st.id),
                        ));
                    } else {
                        let added_id = new_st.id.clone();
                        draft.storages.push(new_st);
                        state.wizard = AddStorageWizard::default();
                        changed = true;
                        *status_banner = Some((
                            true,
                            format!("ストレージ '{added_id}' を追加しました（下のボタンで保存してください）。"),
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
                        ui.colored_label(
                            egui::Color32::from_rgb(130, 145, 165),
                            "[確認中...]",
                        );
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
                egui::ComboBox::from_id_salt(format!("wiz_row_media_{idx}"))
                    .selected_text(st.media.as_str())
                    .width(85.0)
                    .show_ui(ui, |ui| {
                        for m in [
                            MediaType::Nvme,
                            MediaType::Ssd,
                            MediaType::Hdd,
                            MediaType::Nas,
                            MediaType::Removable,
                        ] {
                            changed |= ui
                                .selectable_value(&mut st.media, m, m.as_str())
                                .changed();
                        }
                    });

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

fn render_advanced_mode(ui: &mut egui::Ui, draft: &mut ConfigDraft) -> bool {
    let mut changed = false;
    let mut adv_changed = false;

    ui.colored_label(
        egui::Color32::from_rgb(180, 130, 50),
        "※ 詳細項目（拡張子・並列数・レンズ辞書等）を変更して保存すると、TOML 全体が整形出力されます（.bak 自動退避付き）。",
    );
    ui.add_space(4.0);

    // 1. Host & General & Performance & Exif
    ui.collapsing(
        "基本・性能・EXIF 設定 ([host] / [general] / [hash] / [performance] / [exif])",
        |ui| {
            egui::Grid::new("adv_general_grid")
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("host.id:");
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut draft.host_id).desired_width(280.0))
                        .changed();
                    ui.end_row();

                    ui.label("host.name:");
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut draft.host_name).desired_width(280.0))
                        .changed();
                    ui.end_row();

                    ui.label("general.db_path:");
                    ui.horizontal(|ui| {
                        changed |= ui
                            .add(egui::TextEdit::singleline(&mut draft.db_path).desired_width(300.0))
                            .changed();
                        if ui.button("既存 DB を選択...").clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("SQLite DB", &["db", "sqlite", "sqlite3"])
                                .pick_file()
                            {
                                draft.db_path = p.to_string_lossy().into_owned();
                                changed = true;
                            }
                        }
                        if ui.button("新規作成先...").clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("SQLite DB", &["db"])
                                .set_file_name("wing-photovault.db")
                                .save_file()
                            {
                                draft.db_path = p.to_string_lossy().into_owned();
                                changed = true;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("general.log_dir:");
                    adv_changed |= ui
                        .add(egui::TextEdit::singleline(&mut draft.log_dir).desired_width(340.0))
                        .changed();
                    ui.end_row();

                    ui.label("image_exts (カンマ区切り):");
                    adv_changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut draft.image_exts_csv)
                                .desired_width(420.0),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("video_exts (カンマ区切り):");
                    adv_changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut draft.video_exts_csv)
                                .desired_width(420.0),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("sidecar_exts (カンマ区切り):");
                    adv_changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut draft.sidecar_exts_csv)
                                .desired_width(420.0),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("スキャン設定:");
                    ui.horizontal(|ui| {
                        adv_changed |= ui
                            .checkbox(&mut draft.incremental, "差分スキャン (incremental)")
                            .changed();
                        adv_changed |= ui
                            .checkbox(
                                &mut draft.follow_symlinks,
                                "シンボリックリンク追従 (非推奨)",
                            )
                            .changed();
                    });
                    ui.end_row();

                    ui.label("ハッシュ方式:");
                    ui.horizontal(|ui| {
                        adv_changed |= ui
                            .selectable_value(
                                &mut draft.hash_algorithm,
                                HashAlgorithm::Blake3,
                                "blake3 (推奨)",
                            )
                            .changed();
                        adv_changed |= ui
                            .selectable_value(
                                &mut draft.hash_algorithm,
                                HashAlgorithm::Sha256,
                                "sha256",
                            )
                            .changed();
                        adv_changed |= ui
                            .checkbox(&mut draft.partial_hash_enabled, "部分ハッシュ有効")
                            .changed();
                    });
                    ui.end_row();

                    ui.label("並列 I/O ワーカー数:");
                    ui.horizontal(|ui| {
                        ui.label("NVMe:");
                        adv_changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut draft.nvme_io_workers_text)
                                    .desired_width(36.0)
                                    .hint_text("auto"),
                            )
                            .changed();
                        ui.label("SSD:");
                        adv_changed |= ui
                            .add(egui::DragValue::new(&mut draft.ssd_io_workers).range(1..=32))
                            .changed();
                        ui.label("HDD:");
                        adv_changed |= ui
                            .add(egui::DragValue::new(&mut draft.hdd_io_workers).range(1..=8))
                            .changed();
                        ui.label("NAS:");
                        adv_changed |= ui
                            .add(egui::DragValue::new(&mut draft.nas_io_workers).range(1..=16))
                            .changed();
                        ui.label("Batch:");
                        adv_changed |= ui
                            .add(egui::DragValue::new(&mut draft.db_batch_size).range(10..=10000))
                            .changed();
                    });
                    ui.end_row();

                    ui.label("EXIF バックエンド:");
                    ui.horizontal(|ui| {
                        for (val, lbl) in [
                            (ExifBackend::Auto, "auto (推奨)"),
                            (ExifBackend::Native, "native"),
                            (ExifBackend::ExifTool, "exiftool"),
                            (ExifBackend::None, "none"),
                        ] {
                            adv_changed |= ui
                                .selectable_value(&mut draft.exif_backend, val, lbl)
                                .changed();
                        }
                        adv_changed |= ui
                            .checkbox(&mut draft.persistent_exiftool, "常駐 ExifTool")
                            .changed();
                    });
                    ui.end_row();

                    ui.label("exiftool_path:");
                    ui.horizontal(|ui| {
                        adv_changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut draft.exiftool_path)
                                    .desired_width(340.0),
                            )
                            .changed();
                        if ui.button("選択...").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_file() {
                                draft.exiftool_path = p.to_string_lossy().into_owned();
                                adv_changed = true;
                            }
                        }
                    });
                    ui.end_row();
                });
        },
    );

    ui.add_space(6.0);

    // 2. Storages full editor
    ui.horizontal(|ui| {
        ui.strong(format!("ストレージ詳細定義 ([[storages]]: {} 件)", draft.storages.len()));
        if ui.button("＋ ローカル追加").clicked() {
            let idx = draft.storages.len() + 1;
            draft.storages.push(StorageDraft::new_managed(idx));
            changed = true;
        }
        if ui.button("＋ 外部 NAS 追加 (ReadOnly)").clicked() {
            let idx = draft.storages.len() + 1;
            draft.storages.push(StorageDraft::new_external_nas(idx));
            changed = true;
        }
    });

    let mut remove_storage_idx = None;
    for (idx, st) in draft.storages.iter_mut().enumerate() {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong(format!("#{}", idx + 1));
                ui.label("ID:");
                changed |= ui
                    .add(egui::TextEdit::singleline(&mut st.id).desired_width(150.0))
                    .changed();
                ui.label("ルート:");
                changed |= ui
                    .add(egui::TextEdit::singleline(&mut st.root).desired_width(250.0))
                    .changed();
                if ui.button("フォルダ...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        st.root = p.to_string_lossy().into_owned();
                        changed = true;
                    }
                }
                if ui.button("削除").clicked() {
                    remove_storage_idx = Some(idx);
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.label("media:");
                egui::ComboBox::from_id_salt(format!("adv_media_{idx}"))
                    .selected_text(st.media.as_str())
                    .width(85.0)
                    .show_ui(ui, |ui| {
                        for m in [
                            MediaType::Nvme,
                            MediaType::Ssd,
                            MediaType::Hdd,
                            MediaType::Nas,
                            MediaType::Removable,
                        ] {
                            changed |= ui
                                .selectable_value(&mut st.media, m, m.as_str())
                                .changed();
                        }
                    });

                ui.label("tier:");
                egui::ComboBox::from_id_salt(format!("adv_tier_{idx}"))
                    .selected_text(st.tier.as_str())
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        for t in [
                            StorageTier::Hot,
                            StorageTier::Warm,
                            StorageTier::Archive,
                            StorageTier::Backup,
                            StorageTier::Quarantine,
                        ] {
                            changed |= ui.selectable_value(&mut st.tier, t, t.as_str()).changed();
                        }
                    });

                ui.label("backup:");
                egui::ComboBox::from_id_salt(format!("adv_backup_{idx}"))
                    .selected_text(st.backup_mode.as_str())
                    .width(85.0)
                    .show_ui(ui, |ui| {
                        for b in [BackupMode::None, BackupMode::Managed, BackupMode::External] {
                            if ui
                                .selectable_value(&mut st.backup_mode, b, b.as_str())
                                .changed()
                            {
                                st.enforce_invariants();
                                changed = true;
                            }
                        }
                    });

                ui.label("access:");
                let locked_ro = st.backup_mode == BackupMode::External;
                ui.add_enabled_ui(!locked_ro, |ui| {
                    egui::ComboBox::from_id_salt(format!("adv_access_{idx}"))
                        .selected_text(st.access_mode.as_str())
                        .width(90.0)
                        .show_ui(ui, |ui| {
                            for a in [AccessMode::Managed, AccessMode::ReadOnly] {
                                changed |= ui
                                    .selectable_value(&mut st.access_mode, a, a.as_str())
                                    .changed();
                            }
                        });
                });

                ui.label("domain:");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut st.failure_domain)
                            .desired_width(100.0)
                            .hint_text("任意"),
                    )
                    .changed();

                ui.label("volume_id:");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut st.volume_id)
                            .desired_width(90.0)
                            .hint_text("任意"),
                    )
                    .changed();

                ui.label("priority:");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut st.priority_text)
                            .desired_width(44.0)
                            .hint_text("auto"),
                    )
                    .changed();

                ui.label("workers:");
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut st.io_workers_text)
                            .desired_width(40.0)
                            .hint_text("auto"),
                    )
                    .changed();
            });

            ui.horizontal(|ui| {
                ui.label("exclude_paths (1行1パス):");
                changed |= ui
                    .add(
                        egui::TextEdit::multiline(&mut st.exclude_paths_text)
                            .desired_rows(1)
                            .desired_width(460.0),
                    )
                    .changed();
            });
        });
    }
    if let Some(idx) = remove_storage_idx {
        draft.storages.remove(idx);
        changed = true;
    }

    ui.add_space(6.0);

    // 3. Lens aliases
    ui.horizontal(|ui| {
        ui.strong(format!(
            "レンズエイリアス ([exif.lens_aliases]: {} 件)",
            draft.lens_aliases.len()
        ));
        if ui.button("＋ 行追加").clicked() {
            draft.lens_aliases.push(LensAliasRow {
                raw: String::new(),
                normalized: String::new(),
            });
            adv_changed = true;
        }
        if ui.button("旧機種レンズ例を挿入").clicked() {
            draft.add_sample_lens_aliases();
            adv_changed = true;
        }
    });

    let mut remove_alias_idx = None;
    egui::Grid::new("adv_lens_aliases_grid")
        .num_columns(3)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            if !draft.lens_aliases.is_empty() {
                ui.strong("元のレンズ名 (lens_model_raw)");
                ui.strong("正規化後 (lens_model)");
                ui.label("");
                ui.end_row();
            }
            for (idx, row) in draft.lens_aliases.iter_mut().enumerate() {
                adv_changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut row.raw)
                            .desired_width(220.0)
                            .hint_text("例: Unknown 100-400mm"),
                    )
                    .changed();
                adv_changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut row.normalized)
                            .desired_width(340.0)
                            .hint_text("例: EF100-400mm f/4.5-5.6L IS USM"),
                    )
                    .changed();
                if ui.button("削除").clicked() {
                    remove_alias_idx = Some(idx);
                }
                ui.end_row();
            }
        });
    if let Some(idx) = remove_alias_idx {
        draft.lens_aliases.remove(idx);
        adv_changed = true;
    }

    if adv_changed {
        draft.advanced_sections_dirty = true;
        changed = true;
    }
    changed
}
