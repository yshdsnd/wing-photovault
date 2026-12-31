use eframe::egui;
use wing_photovault_core::ipc::DaemonJobSummary;

use crate::app::{MonitorTargetState, WingUiApp};
use crate::check_model::human_bytes;
use crate::jobs_model::{
    compute_progress_fraction, count_job_buckets, format_eta_secs, format_rate_bps,
    job_state_label_and_color, JobControlAction, MonitorSource,
};
use crate::ui_common::{COLOR_ERR, COLOR_INFO, COLOR_MUTED, COLOR_OK, COLOR_WARN};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JobCardActions {
    pub(crate) can_pause: bool,
    pub(crate) can_cancel: bool,
    pub(crate) can_resume: bool,
    pub(crate) show_interrupted_recovery_hint: bool,
    pub(crate) show_non_resumable_hint: bool,
}

/// Match button visibility strictly to `wingpv jobs` / `JobsDatabase::request_control` semantics
/// and whether the persisted job arguments support safe re-dispatch (`resumable`).
pub(crate) fn job_card_actions(state: &str, resumable: bool) -> JobCardActions {
    match state {
        "running" => JobCardActions {
            can_pause: true,
            can_cancel: true,
            can_resume: false,
            show_interrupted_recovery_hint: false,
            show_non_resumable_hint: !resumable,
        },
        "pausing" | "queued" => JobCardActions {
            can_pause: false,
            can_cancel: true,
            can_resume: false,
            show_interrupted_recovery_hint: false,
            show_non_resumable_hint: false,
        },
        "paused" | "blocked" => JobCardActions {
            can_pause: false,
            can_cancel: true,
            can_resume: resumable,
            show_interrupted_recovery_hint: false,
            show_non_resumable_hint: !resumable,
        },
        "interrupted" => JobCardActions {
            can_pause: false,
            can_cancel: false,
            can_resume: false,
            show_interrupted_recovery_hint: true,
            show_non_resumable_hint: false,
        },
        _ => JobCardActions {
            can_pause: false,
            can_cancel: false,
            can_resume: false,
            show_interrupted_recovery_hint: false,
            show_non_resumable_hint: false,
        },
    }
}

pub(crate) fn render_jobs_view(app: &mut WingUiApp, ctx: &egui::Context, ui: &mut egui::Ui) {
    let snap = app.jobs_monitor.snapshot();
    let (active_count, queued_count, attention_count) = count_job_buckets(&snap.jobs);
    let daemon_connected = matches!(snap.source, MonitorSource::DaemonIpc { .. });
    let target_state = app.monitor_target_state();
    let target_ready = matches!(target_state, MonitorTargetState::Ready { .. });

    ui.heading("ジョブ監視・常駐マネージャー");
    ui.add_space(4.0);

    match target_state {
        MonitorTargetState::Ready { .. } => {}
        MonitorTargetState::ExternalFileChanged => {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(
                        COLOR_WARN,
                        "設定ファイルが外部で変更されました。誤操作防止のためジョブ監視と操作を一時無効化しています。設定を再読み込みしてください。",
                    );
                    ui.add_enabled_ui(!app.runner.is_running(), |ui| {
                        if ui.button("設定を再読み込み").clicked() {
                            let cfg = app.config_path.clone();
                            app.load_from_path(cfg, ctx);
                        }
                    });
                });
            });
            ui.add_space(4.0);
        }
        MonitorTargetState::UnsavedOrSwitching => {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.colored_label(
                    COLOR_WARN,
                    "設定が未保存または切替途中のため、ジョブ監視と操作を一時無効化しています。先に設定を保存または読み込み直してください。",
                );
            });
            ui.add_space(4.0);
        }
    }

    // Connection header & daemon controls
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            match &snap.source {
                MonitorSource::DaemonIpc { endpoint } => {
                    ui.colored_label(
                        COLOR_OK,
                        format!("● 常駐マネージャー接続中 (IPC: {endpoint})"),
                    );
                }
                MonitorSource::CliPolling => {
                    ui.colored_label(COLOR_MUTED, "○ CLI 単独監視モード（定期ポーリング）");
                }
                MonitorSource::Disconnected => {
                    ui.colored_label(COLOR_MUTED, "○ 未接続");
                }
            }

            ui.separator();
            ui.label(format!(
                "実行中: {active_count} / 待機中: {queued_count} / 要確認: {attention_count}"
            ));
            if snap.loading {
                ui.spinner();
            }

            ui.separator();
            ui.add_enabled_ui(target_ready, |ui| {
                if ui.button("今すぐ更新").clicked() {
                    app.jobs_monitor.request_refresh();
                }
                ui.add_enabled_ui(!snap.recovery_in_progress, |ui| {
                    if ui.button("中断チェック (Dry-run)").clicked() {
                        app.jobs_monitor.resume_interrupted(true, ctx.clone());
                    }
                });
                if daemon_connected {
                    if ui.button("常駐マネージャー停止").clicked() {
                        app.jobs_monitor.stop_daemon(ctx.clone());
                    }
                } else if ui.button("常駐マネージャー起動").clicked() {
                    app.jobs_monitor.start_daemon(ctx.clone());
                }
            });
            if snap.recovery_in_progress {
                ui.spinner();
                ui.small("復旧処理中...");
            }

            ui.separator();
            if ui.checkbox(&mut app.notifications_enabled, "OS 通知").changed()
                && !app.notifications_enabled
            {
                app.notifier.clear_pending();
            }
            if app.tray.is_active() {
                ui.checkbox(&mut app.close_to_tray, "閉じる時にトレイへ格納");
            }
        });

        if let Some((ok, msg)) = &snap.last_action {
            ui.add_space(2.0);
            ui.colored_label(if *ok { COLOR_INFO } else { COLOR_ERR }, msg);
        }
        if let Some(err) = &snap.error {
            ui.add_space(2.0);
            ui.colored_label(COLOR_ERR, format!("監視エラー: {err}"));
        }
    });

    ui.add_space(6.0);

    let (active_jobs, recent_jobs): (Vec<&DaemonJobSummary>, Vec<&DaemonJobSummary>) = snap
        .jobs
        .iter()
        .partition(|j| {
            matches!(
                j.state.as_str(),
                "running" | "pausing" | "cancelling" | "recovering" | "queued" | "paused"
            )
        });
    let interrupted_count = snap
        .jobs
        .iter()
        .filter(|j| j.state == "interrupted")
        .count();

    let preview_has_findings = snap.last_recovery_preview.is_some_and(|p| {
        p.detected_interrupted > 0 || p.recovered_and_queued > 0 || p.blocked > 0
    });

    if interrupted_count > 0 || preview_has_findings {
        let banner_text = match snap.last_recovery_preview {
            Some(p) if preview_has_findings => format!(
                "中断チェック結果（カタログ全件対象）: 検出 {} 件 / 再開可能 {} 件 / 保留 {} 件。以下の一括操作は対象カタログ内の全中断ジョブ（表示上限外を含む）を処理します（import / move / キャンセル・手動停止要求は保留）。",
                p.detected_interrupted, p.recovered_and_queued, p.blocked
            ),
            _ => format!(
                "中断されたジョブが {interrupted_count} 件あります。以下の一括操作は対象カタログ内の全中断ジョブ（表示上限外を含む）を Fail Closed で検証・復旧します（import / move / キャンセル・手動停止要求は保留）。"
            ),
        };
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(COLOR_ERR, banner_text);
                ui.add_enabled_ui(target_ready && !snap.recovery_in_progress, |ui| {
                    if ui.button("中断チェック (Dry-run)").clicked() {
                        app.jobs_monitor.resume_interrupted(true, ctx.clone());
                    }
                    if ui.button("全中断ジョブを一括復旧・再開").clicked() {
                        app.jobs_monitor.resume_interrupted(false, ctx.clone());
                    }
                });
            });
        });
        ui.add_space(6.0);
    }

    egui::ScrollArea::vertical()
        .id_salt("jobs_monitor_scroll")
        .show(ui, |ui| {
            ui.strong(format!("実行中・待機中・一時停止 ({})", active_jobs.len()));
            ui.add_space(2.0);
            if active_jobs.is_empty() {
                ui.colored_label(COLOR_MUTED, "現在アクティブなジョブはありません。");
            } else {
                for job in active_jobs {
                    render_job_card(app, ctx, ui, job, true, target_ready);
                    ui.add_space(4.0);
                }
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(4.0);

            ui.strong(format!("完了・保留・エラー履歴 ({})", recent_jobs.len()));
            ui.add_space(2.0);
            if recent_jobs.is_empty() {
                ui.colored_label(COLOR_MUTED, "履歴はまだありません。");
            } else {
                for job in recent_jobs {
                    render_job_card(app, ctx, ui, job, false, target_ready);
                    ui.add_space(4.0);
                }
            }

            if !snap.recent_transitions.is_empty() {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(4.0);
                ui.collapsing(
                    format!("最近の状態遷移 ({})", snap.recent_transitions.len()),
                    |ui| {
                        for ev in &snap.recent_transitions {
                            let (to_lbl, to_color) = job_state_label_and_color(&ev.to_state, None);
                            ui.horizontal_wrapped(|ui| {
                                ui.colored_label(to_color, format!("[{to_lbl}]"));
                                ui.label(format!(
                                    "{} ({}) {} → {}",
                                    ev.op_type,
                                    short_job_id(&ev.job_id),
                                    ev.from_state,
                                    ev.to_state
                                ));
                                if let Some(code) = &ev.error_code {
                                    ui.colored_label(COLOR_WARN, format!("code={code}"));
                                }
                                if let Some(msg) = &ev.message {
                                    ui.small(msg);
                                }
                            });
                        }
                    },
                );
            }
        });
}

fn short_job_id(id: &str) -> &str {
    if id.len() > 12 {
        &id[..12]
    } else {
        id
    }
}

fn render_job_card(
    app: &WingUiApp,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    job: &DaemonJobSummary,
    show_progress: bool,
    target_ready: bool,
) {
    let (state_label, state_color) =
        job_state_label_and_color(&job.state, job.pause_reason.as_deref());
    let actions = job_card_actions(&job.state, job.resumable);

    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(state_color, egui::RichText::new(format!("[{state_label}]")).strong());
            ui.strong(&job.op_type);
            ui.small(format!("priority={} id={}", job.priority, short_job_id(&job.job_id)));
            if let Some(phase) = &job.phase {
                ui.separator();
                ui.small(format!("phase={phase}"));
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(target_ready, |ui| {
                    if actions.can_cancel {
                        let cancel_label = if job.state == "running" {
                            "安全に中断"
                        } else {
                            "キャンセル"
                        };
                        if ui.small_button(cancel_label).clicked() {
                            app.jobs_monitor.send_control(
                                JobControlAction::Cancel,
                                job.job_id.clone(),
                                ctx.clone(),
                            );
                        }
                    }
                    if actions.can_pause && ui.small_button("一時停止").clicked() {
                        app.jobs_monitor.send_control(
                            JobControlAction::Pause,
                            job.job_id.clone(),
                            ctx.clone(),
                        );
                    }
                    if actions.can_resume && ui.small_button("再開").clicked() {
                        app.jobs_monitor.send_control(
                            JobControlAction::Resume,
                            job.job_id.clone(),
                            ctx.clone(),
                        );
                    }
                });
            });
        });

        if show_progress {
            ui.add_space(3.0);
            let frac = compute_progress_fraction(job);
            let bar = match frac {
                Some(f) => egui::ProgressBar::new(f)
                    .show_percentage()
                    .animate(job.state == "running"),
                None => egui::ProgressBar::new(0.0)
                    .text(if job.state == "running" {
                        "進行中..."
                    } else {
                        "待機中"
                    })
                    .animate(job.state == "running"),
            };
            ui.add(bar);
        }

        ui.horizontal_wrapped(|ui| {
            let unit = job.progress_unit.as_deref().unwrap_or("");
            let items = match job.progress_total {
                Some(total) if total > 0 => format!("{} / {} {unit}", job.progress_done, total),
                _ => format!("{} {unit}", job.progress_done),
            };
            ui.small(format!("件数: {}", items.trim()));
            ui.separator();
            let bytes = match job.bytes_total {
                Some(total) if total > 0 => {
                    format!("{} / {}", human_bytes(job.bytes_done), human_bytes(total))
                }
                _ => human_bytes(job.bytes_done),
            };
            ui.small(format!("容量: {bytes}"));
            if show_progress || job.rate_bps.is_some() {
                ui.separator();
                ui.small(format!("速度: {}", format_rate_bps(job.rate_bps)));
                ui.separator();
                ui.small(format!("ETA: {}", format_eta_secs(job.eta_secs)));
            }
        });

        if actions.show_interrupted_recovery_hint {
            ui.colored_label(
                COLOR_ERR,
                "復旧が必要です: 上部の「中断チェック (Dry-run)」「全中断ジョブを一括復旧・再開」（対象カタログの全中断ジョブを一括処理）または `wingpv jobs --resume-interrupted` / `wingpv journal --recover` を実行してください。",
            );
        }
        if actions.show_non_resumable_hint {
            let hint = if job.state == "running" {
                "※ 自動再開非対応: 一時停止後は同じ操作を再実行してください"
            } else {
                "※ 自動再開非対応のため、同じ操作を再度実行してください"
            };
            ui.colored_label(COLOR_WARN, hint);
        }

        if job.error_code.is_some() || job.message.is_some() {
            ui.horizontal_wrapped(|ui| {
                if let Some(code) = &job.error_code {
                    ui.colored_label(COLOR_WARN, format!("コード: {code}"));
                }
                if let Some(msg) = &job.message {
                    let color = if matches!(job.state.as_str(), "failed" | "interrupted") {
                        COLOR_ERR
                    } else if job.state == "blocked" {
                        COLOR_WARN
                    } else {
                        COLOR_MUTED
                    };
                    ui.colored_label(color, msg);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests;
