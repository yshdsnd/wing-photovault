use eframe::egui;

use crate::app::{OrganizeSection, WingUiApp};
use crate::runner::{
    build_duplicates_args, build_journal_args, build_link_derivatives_args,
    build_normalize_lenses_args, build_prune_missing_args, build_quarantine_duplicates_args,
    build_quarantine_list_args, build_recover_args, build_restore_args, build_verify_args,
    JournalParams,
};
use crate::ui_common::{render_folder_picker_inline, render_runner_output, StepClick};

pub(crate) fn render_organize_view(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    let running = app.runner.is_running();
    ui.heading("整理・保守（すべて 2 段階プレビュー確認付き）");
    ui.add_space(4.0);

    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(
            &mut app.organize_section,
            OrganizeSection::DuplicatesQuarantine,
            "重複の整理・隔離/復元",
        );
        ui.selectable_value(
            &mut app.organize_section,
            OrganizeSection::LinkDerivatives,
            "レタッチ派生物の紐付け",
        );
        ui.selectable_value(
            &mut app.organize_section,
            OrganizeSection::PruneMissing,
            "missing レコード掃除",
        );
        ui.selectable_value(
            &mut app.organize_section,
            OrganizeSection::NormalizeLenses,
            "レンズ名の正規化",
        );
        ui.selectable_value(
            &mut app.organize_section,
            OrganizeSection::VerifyIntegrity,
            "破損検証 (verify)",
        );
        ui.selectable_value(
            &mut app.organize_section,
            OrganizeSection::RecoverJournal,
            "ジャーナル解消・一時ファイル掃除 (recover)",
        );
    });
    ui.add_space(6.0);

    match app.organize_section {
        OrganizeSection::DuplicatesQuarantine => {
            render_duplicates_quarantine_section(app, ctx, ui, running);
        }
        OrganizeSection::LinkDerivatives => render_link_derivatives_section(app, ctx, ui),
        OrganizeSection::PruneMissing => render_prune_missing_section(app, ctx, ui),
        OrganizeSection::NormalizeLenses => render_normalize_lenses_section(app, ctx, ui),
        OrganizeSection::VerifyIntegrity => render_verify_integrity_section(app, ctx, ui),
        OrganizeSection::RecoverJournal => render_recover_journal_section(app, ctx, ui, running),
    }

    ui.separator();
    render_runner_output(ui, &app.runner);
}

fn render_duplicates_quarantine_section(
    app: &mut WingUiApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    running: bool,
) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("1) 重複ファイルの検出（読み取り専用）");
        ui.horizontal(|ui| {
            ui.label("対象ストレージ (任意):");
            ui.add(
                egui::TextEdit::singleline(&mut app.duplicates_storage)
                    .desired_width(150.0)
                    .hint_text("空で全体"),
            );
            ui.checkbox(
                &mut app.duplicates_include_backups,
                "バックアップ内の重複も表示（保護マーク付き）",
            );
            ui.add_enabled_ui(!running, |ui| {
                if ui.button("重複一覧を表示 (duplicates)").clicked() {
                    let args = build_duplicates_args(
                        &app.config_path,
                        false,
                        &app.duplicates_storage,
                        app.duplicates_include_backups,
                        50,
                    );
                    app.run_cli(ctx, args, None);
                }
                if ui.button("現在の隔離一覧 (quarantine --list)").clicked() {
                    let args = build_quarantine_list_args(&app.config_path);
                    app.run_cli(ctx, args, None);
                }
            });
        });

        ui.separator();
        ui.strong("2) 重複ファイルの安全隔離 (duplicates --quarantine)");
        ui.small("※ 健全な keep コピーが確認できた重複のみを隔離します。read_only / external バックアップには一切触れません。");
        ui.horizontal_wrapped(|ui| {
            ui.label("対象ストレージ:");
            ui.add(
                egui::TextEdit::singleline(&mut app.quarantine_params.storage)
                    .desired_width(130.0)
                    .hint_text("任意"),
            );
            ui.label("隔離先フォルダ (--to):");
            render_folder_picker_inline(
                ui,
                &mut app.quarantine_params.to_dir,
                180.0,
                "tier=quarantine設定時は空可",
                "選択...",
                true,
            );
            ui.label("最大グループ:");
            ui.add(
                egui::TextEdit::singleline(&mut app.quarantine_params.limit).desired_width(50.0),
            );
        });

        let q_preview =
            build_quarantine_duplicates_args(&app.config_path, &app.quarantine_params, true);
        let q_key = format!("quarantine|{}", q_preview.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &q_key,
            true,
            "1. 隔離予定をプレビュー (--dry-run)",
            "2. 重複を隔離実行",
            "隔離対象を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, q_preview, Some(q_key)),
            StepClick::Execute => {
                let exec_args = build_quarantine_duplicates_args(
                    &app.config_path,
                    &app.quarantine_params,
                    false,
                );
                app.run_cli(ctx, exec_args, None);
            }
            StepClick::None => {}
        }

        ui.separator();
        ui.strong("3) 隔離済みファイルの復元 (restore)");
        ui.horizontal(|ui| {
            ui.checkbox(&mut app.quarantine_params.restore_all, "全件復元 (--all)");
            ui.add_enabled_ui(!app.quarantine_params.restore_all, |ui| {
                ui.label("隔離 ID:");
                ui.add(
                    egui::TextEdit::singleline(&mut app.quarantine_params.restore_id)
                        .desired_width(80.0)
                        .hint_text("例: 1"),
                );
            });
        });
        let can_restore = app.quarantine_params.restore_all
            || app
                .quarantine_params
                .restore_id
                .trim()
                .parse::<i64>()
                .is_ok();
        let r_preview = build_restore_args(&app.config_path, &app.quarantine_params, true);
        let r_key = format!("restore|{}", r_preview.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &r_key,
            can_restore,
            "1. 復元予定をプレビュー (--dry-run)",
            "2. 復元を実行",
            "復元予定を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, r_preview, Some(r_key)),
            StepClick::Execute => {
                let exec_args = build_restore_args(&app.config_path, &app.quarantine_params, false);
                app.run_cli(ctx, exec_args, None);
            }
            StepClick::None => {}
        }
    });
}

fn render_link_derivatives_section(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("レタッチ・縮小 JPEG を元アセットへ安全紐付け (derivatives --link)");
        ui.small("※ 撮影日時・ファイル名・EXIF ガードを満たす候補のみを role='exported' として元 Asset へ統合します（実ファイルは変更しません）。");
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("候補ストレージ (任意):");
            ui.add(egui::TextEdit::singleline(&mut app.link_params.storage).desired_width(140.0));
            ui.label("パス部分一致 (任意):");
            ui.add(
                egui::TextEdit::singleline(&mut app.link_params.path_contains)
                    .desired_width(160.0),
            );
            ui.checkbox(&mut app.link_params.raw_only, "RAW 親のみ (--raw-only)");
        });
        ui.add_space(6.0);
        let preview_args = build_link_derivatives_args(&app.config_path, &app.link_params, true);
        let key = format!("link_deriv|{}", preview_args.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &key,
            true,
            "1. 紐付け予定をプレビュー (--dry-run)",
            "2. 紐付けを実行",
            "紐付け対象を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(key)),
            StepClick::Execute => {
                let exec = build_link_derivatives_args(&app.config_path, &app.link_params, false);
                app.run_cli(ctx, exec, None);
            }
            StepClick::None => {}
        }
    });
}

fn render_prune_missing_section(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("不要な missing レコードの DB 掃除 (missing --prune)");
        ui.small("※ 確認済みの presence='missing' 行だけを SQLite カタログから削除します。ディスク上の実ファイルには一切触れません。");
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("対象ストレージ (任意):");
            ui.add(egui::TextEdit::singleline(&mut app.prune_params.storage).desired_width(150.0));
            ui.label("パス部分一致 (例: ._ ):");
            ui.add(
                egui::TextEdit::singleline(&mut app.prune_params.path_contains)
                    .desired_width(160.0),
            );
            ui.label("表示件数:");
            ui.add(egui::TextEdit::singleline(&mut app.prune_params.show).desired_width(55.0));
        });
        ui.add_space(6.0);
        let preview_args = build_prune_missing_args(&app.config_path, &app.prune_params, true);
        let key = format!("prune_missing|{}", preview_args.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &key,
            true,
            "1. 削除予定をプレビュー (--dry-run)",
            "2. missing レコードを掃除実行",
            "削除対象レコードを確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(key)),
            StepClick::Execute => {
                let exec = build_prune_missing_args(&app.config_path, &app.prune_params, false);
                app.run_cli(ctx, exec, None);
            }
            StepClick::None => {}
        }
    });
}

fn render_normalize_lenses_section(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("レンズ名の正規化 (normalize-lenses)");
        ui.small("※ 再スキャン不要で、設定ファイルの [exif.lens_aliases] を既存 DB レコードへ再適用します。");
        ui.add_space(6.0);
        let preview_args = build_normalize_lenses_args(&app.config_path, false, true);
        let key = format!("norm_lenses|{}", preview_args.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &key,
            true,
            "1. 変更予定をプレビュー (--dry-run)",
            "2. レンズ正規化を実行",
            "変更予定を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(key)),
            StepClick::Execute => {
                let exec = build_normalize_lenses_args(&app.config_path, false, false);
                app.run_cli(ctx, exec, None);
            }
            StepClick::None => {}
        }
    });
}

fn render_verify_integrity_section(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.strong("ディスク実体のハッシュ再計算・破損検証 (verify)");
        ui.small("※ サイレントビットロットや欠損を検知します（ディスクは完全読み取り専用。本番実行で last_verified_at とジャーナルを更新します）。");
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("対象ストレージ (任意):");
            ui.add(egui::TextEdit::singleline(&mut app.verify_params.storage).desired_width(140.0));
            ui.label("未検証日数 (--older-than-days):");
            ui.add(
                egui::TextEdit::singleline(&mut app.verify_params.older_than_days)
                    .desired_width(60.0)
                    .hint_text("任意"),
            );
            ui.label("上限件数:");
            ui.add(
                egui::TextEdit::singleline(&mut app.verify_params.limit)
                    .desired_width(65.0)
                    .hint_text("0=無制限"),
            );
            ui.label("クールダウン: 毎");
            ui.add(egui::DragValue::new(&mut app.verify_params.cooldown_every).range(0..=50_000));
            ui.label("件/");
            ui.add(egui::DragValue::new(&mut app.verify_params.cooldown_secs).range(0..=300));
            ui.label("秒");
        });
        ui.add_space(4.0);
        ui.checkbox(
            &mut app.verify_bg,
            "本番実行をバックグラウンドで投入 (-b / プレビューはフォアグラウンド)",
        );
        ui.add_space(4.0);
        let preview_args = build_verify_args(&app.config_path, &app.verify_params, true);
        let key = format!("verify|{}", preview_args.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &key,
            true,
            "1. 検証テスト (--dry-run / DB非更新)",
            "2. 検証を実行して DB に記録",
            "検証結果を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(key)),
            StepClick::Execute => {
                let exec = build_verify_args(&app.config_path, &app.verify_params, false);
                if app.verify_bg {
                    app.run_cli_background(ctx, exec);
                } else {
                    app.run_cli(ctx, exec, None);
                }
            }
            StepClick::None => {}
        }
    });
}

fn render_recover_journal_section(
    app: &mut WingUiApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    running: bool,
) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.strong("未完了ジャーナル解消・中断一時ファイル掃除 (recover)");
            ui.add_enabled_ui(!running, |ui| {
                if ui
                    .small_button("未完了ジャーナル一覧 (journal --incomplete)")
                    .clicked()
                {
                    let jp = JournalParams {
                        incomplete: true,
                        ..Default::default()
                    };
                    let args = build_journal_args(&app.config_path, false, &jp);
                    app.run_cli(ctx, args, None);
                }
            });
        });
        ui.small("※ 途中中断で残った未完了ジャーナル（planned 等）を安全に rolled_back へ解消します。`--cleanup-tmp` を有効にすると、書き込み可能ストレージ上の古い `.wingpv-copy-*.tmp` のみ掃除します（read_only / external バックアップは保護）。");
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut app.recover_params.cleanup_tmp,
                "古い中断一時ファイル (.wingpv-copy-*.tmp) も掃除 (--cleanup-tmp)",
            );
            ui.add_enabled_ui(app.recover_params.cleanup_tmp, |ui| {
                ui.label("対象ストレージ (任意):");
                ui.add(
                    egui::TextEdit::singleline(&mut app.recover_params.storage)
                        .desired_width(130.0),
                );
                ui.label("最小経過時間 (分):");
                ui.add(egui::DragValue::new(&mut app.recover_params.min_age_mins).range(0..=1440));
            });
            ui.label("最大ジャーナル件数:");
            ui.add(
                egui::TextEdit::singleline(&mut app.recover_params.limit)
                    .desired_width(55.0)
                    .hint_text("無制限"),
            );
        });
        ui.add_space(6.0);
        let preview_args = build_recover_args(&app.config_path, &app.recover_params, true);
        let key = format!("recover|{}", preview_args.join("\x1f"));
        match app.render_two_step_controls(
            ui,
            &key,
            true,
            "1. 解消・掃除予定をプレビュー (--dry-run)",
            "2. recover を実行",
            "解消・掃除予定を確認しました",
        ) {
            StepClick::Preview => app.run_cli(ctx, preview_args, Some(key)),
            StepClick::Execute => {
                let exec = build_recover_args(&app.config_path, &app.recover_params, false);
                app.run_cli(ctx, exec, None);
            }
            StepClick::None => {}
        }
    });
}
