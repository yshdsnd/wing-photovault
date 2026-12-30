use std::path::Path;

use eframe::egui;

use crate::app::WingUiApp;
use crate::runner::{
    build_export_manifest_args, build_import_manifest_args, build_journal_args, build_scan_args,
    build_simple_args, build_stats_args, StatsCategoryUi,
};
use crate::ui_common::render_runner_output;

pub(crate) fn render_expert_view(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    let running = app.runner.is_running();
    ui.heading("上級者向けツール（scan / stats / manifest / journal）");
    ui.add_space(4.0);

    // Quick inspection & stats
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut app.query_json, "JSON (--format json)");
            ui.separator();
            ui.add_enabled_ui(!running, |ui| {
                if ui.button("db init (DB 初期化)").clicked() {
                    let mut args = build_simple_args(&app.config_path, app.query_json, "db");
                    args.push("init".to_string());
                    app.run_cli(ctx, args, None);
                }
                if ui.button("check").clicked() {
                    let args = build_simple_args(&app.config_path, app.query_json, "check");
                    app.run_cli(ctx, args, None);
                }
                if ui.button("db status").clicked() {
                    let mut args = build_simple_args(&app.config_path, app.query_json, "db");
                    args.push("status".to_string());
                    app.run_cli(ctx, args, None);
                }
                if ui.button("stats").clicked() {
                    let args =
                        build_stats_args(&app.config_path, app.query_json, &app.stats_params);
                    app.run_cli(ctx, args, None);
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.small("stats カテゴリ:");
            ui.selectable_value(
                &mut app.stats_params.category,
                StatsCategoryUi::Summary,
                "概要 (summary)",
            );
            ui.selectable_value(
                &mut app.stats_params.category,
                StatsCategoryUi::Storage,
                "ストレージ (storage)",
            );
            ui.selectable_value(
                &mut app.stats_params.category,
                StatsCategoryUi::Gear,
                "機材 (gear)",
            );
            ui.selectable_value(
                &mut app.stats_params.category,
                StatsCategoryUi::Photos,
                "撮影傾向 (photos)",
            );
            ui.separator();
            ui.checkbox(&mut app.stats_params.percent, "--percent");
        });
        ui.horizontal_wrapped(|ui| match app.stats_params.category {
            StatsCategoryUi::Summary => {
                ui.small("全体サマリーを表示します（サブコマンドなし）。");
            }
            StatsCategoryUi::Storage => {
                ui.small("storage オプション:");
                ui.checkbox(&mut app.stats_params.storage.by_domain, "--by-domain");
                ui.checkbox(&mut app.stats_params.storage.by_format, "--by-format");
                ui.checkbox(&mut app.stats_params.storage.coverage, "--coverage");
                ui.small("（未選択時は全て表示）");
            }
            StatsCategoryUi::Gear => {
                ui.small("gear オプション:");
                ui.checkbox(&mut app.stats_params.gear.history, "--history");
                ui.checkbox(&mut app.stats_params.gear.cost, "--cost");
                ui.checkbox(
                    &mut app.stats_params.gear.split_extenders,
                    "--split-extenders",
                );
                ui.small("（カメラ・レンズ別内訳を常に表示）");
            }
            StatsCategoryUi::Photos => {
                ui.small("photos オプション:");
                ui.checkbox(&mut app.stats_params.photos.by_year, "--by-year");
                ui.checkbox(&mut app.stats_params.photos.focal, "--focal");
                ui.checkbox(&mut app.stats_params.photos.focal_35mm, "--35mm");
                ui.small("（未選択時は --by-year + --focal を表示）");
            }
        });
    });

    ui.add_space(4.0);

    // Scan & Journal
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.strong("scan:");
            ui.add(
                egui::TextEdit::singleline(&mut app.scan_params.storage)
                    .desired_width(130.0)
                    .hint_text("storage ID (空=全体)"),
            );
            ui.checkbox(&mut app.scan_params.full, "--full");
            ui.label("クールダウン:");
            ui.add(egui::DragValue::new(&mut app.scan_params.cooldown_every).range(0..=100_000));
            ui.label("件/");
            ui.add(egui::DragValue::new(&mut app.scan_params.cooldown_secs).range(0..=300));
            ui.label("秒  --max-files:");
            ui.add(
                egui::TextEdit::singleline(&mut app.scan_params.max_files)
                    .desired_width(65.0)
                    .hint_text("無制限"),
            );
            ui.checkbox(&mut app.scan_bg, "-b");
            ui.add_enabled_ui(!running, |ui| {
                if ui.button("scan 開始").clicked() {
                    let args = build_scan_args(&app.config_path, &app.scan_params);
                    if app.scan_bg {
                        app.run_cli_background(ctx, args);
                    } else {
                        app.run_cli(ctx, args, None);
                    }
                }
            });
        });

        ui.separator();

        ui.horizontal_wrapped(|ui| {
            ui.strong("journal:");
            ui.add(
                egui::TextEdit::singleline(&mut app.journal_params.op_type)
                    .desired_width(95.0)
                    .hint_text("op-type"),
            );
            ui.add(
                egui::TextEdit::singleline(&mut app.journal_params.state)
                    .desired_width(95.0)
                    .hint_text("state (failed等)"),
            );
            ui.checkbox(&mut app.journal_params.incomplete, "--incomplete");
            ui.add(egui::TextEdit::singleline(&mut app.journal_params.limit).desired_width(45.0));
            ui.add_enabled_ui(!running, |ui| {
                if ui.button("journal 表示").clicked() {
                    let args =
                        build_journal_args(&app.config_path, app.query_json, &app.journal_params);
                    app.run_cli(ctx, args, None);
                }
            });
        });
    });

    ui.add_space(4.0);

    // Manifest import / export
    ui.collapsing("マニフェスト連携 (manifest export / manifest import)", |ui| {
        ui.horizontal(|ui| {
            ui.label("import JSONL:");
            ui.add(
                egui::TextEdit::singleline(&mut app.import_manifest_path).desired_width(260.0),
            );
            if ui.button("選択...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("JSONL Manifest", &["jsonl", "json"])
                    .pick_file()
                {
                    app.import_manifest_path = p.to_string_lossy().into_owned();
                }
            }
            ui.add(
                egui::TextEdit::singleline(&mut app.import_storage_override)
                    .desired_width(120.0)
                    .hint_text("--storage (任意)"),
            );
            ui.add_enabled_ui(
                !running && !app.import_manifest_path.trim().is_empty(),
                |ui| {
                    if ui.button("manifest import").clicked() {
                        let args = build_import_manifest_args(
                            &app.config_path,
                            Path::new(app.import_manifest_path.trim()),
                            &app.import_storage_override,
                        );
                        app.run_cli(ctx, args, None);
                    }
                },
            );
        });

        ui.horizontal(|ui| {
            ui.label("export storage:");
            ui.add(egui::TextEdit::singleline(&mut app.export_storage_id).desired_width(130.0));
            ui.label("出力先:");
            ui.add(egui::TextEdit::singleline(&mut app.export_output_path).desired_width(220.0));
            if ui.button("保存先...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("JSONL Manifest", &["jsonl"])
                    .set_file_name("manifest.jsonl")
                    .save_file()
                {
                    app.export_output_path = p.to_string_lossy().into_owned();
                }
            }
            ui.add_enabled_ui(
                !running
                    && !app.export_storage_id.trim().is_empty()
                    && !app.export_output_path.trim().is_empty(),
                |ui| {
                    if ui.button("manifest export").clicked() {
                        let args = build_export_manifest_args(
                            &app.config_path,
                            &app.export_storage_id,
                            Path::new(app.export_output_path.trim()),
                        );
                        app.run_cli(ctx, args, None);
                    }
                },
            );
        });
    });

    ui.separator();
    render_runner_output(ui, &app.runner);
}
