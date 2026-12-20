use eframe::egui;
use wing_photovault_core::config::ExifBackend;
use wing_photovault_core::model::{AccessMode, BackupMode, HashAlgorithm, StorageTier};

use crate::config_model::{ConfigDraft, LensAliasRow, StorageDraft};
use crate::ui_common::{
    render_db_path_picker, render_folder_picker_inline, render_media_type_combo,
};

pub(super) fn render_advanced_mode(ui: &mut egui::Ui, draft: &mut ConfigDraft) -> bool {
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
                    changed |= render_db_path_picker(ui, &mut draft.db_path);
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
        ui.strong(format!(
            "ストレージ詳細定義 ([[storages]]: {} 件)",
            draft.storages.len()
        ));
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
                changed |=
                    render_folder_picker_inline(ui, &mut st.root, 250.0, "", "フォルダ...", false);
                if ui.button("削除").clicked() {
                    remove_storage_idx = Some(idx);
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.label("media:");
                changed |= render_media_type_combo(ui, format!("adv_media_{idx}"), &mut st.media);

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
