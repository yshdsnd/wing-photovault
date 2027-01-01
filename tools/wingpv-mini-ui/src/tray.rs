use eframe::egui;
use wing_photovault_core::ipc::DaemonJobSummary;

use crate::jobs_model::{count_job_buckets, MonitorSource};
use crate::notifier::is_headless_with;

const ICON_SIZE: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayBadgeState {
    Disconnected,
    Idle,
    Running,
    Attention,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrayStatus {
    pub(crate) badge: TrayBadgeState,
    pub(crate) tooltip: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayAction {
    ShowWindow,
    OpenJobs,
    QuitApp,
}

/// Returns the viewport command used to stow the window when closing to the system tray.
///
/// On Windows, `eframe 0.29` / `winit 0.30` stops delivering `WM_PAINT` / `RedrawRequested`
/// when `ViewportCommand::Visible(false)` (`SW_HIDE`) clears `WS_VISIBLE`, which freezes
/// `App::update()` and prevents tray menu actions (Show / Open Jobs / Quit) from executing.
/// Minimizing (`SW_MINIMIZE`) keeps `WS_VISIBLE` set so `request_repaint()` continues to wake
/// `App::update()` reliably without requiring `unsafe` Win32 code.
pub(crate) fn close_to_tray_command_for(is_windows: bool) -> egui::ViewportCommand {
    if is_windows {
        egui::ViewportCommand::Minimized(true)
    } else {
        egui::ViewportCommand::Visible(false)
    }
}

pub(crate) fn close_to_tray_command() -> egui::ViewportCommand {
    close_to_tray_command_for(cfg!(target_os = "windows"))
}

pub(crate) fn should_skip_tray_with<F>(get_env: F, is_test: bool, check_unix_display: bool) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if is_test {
        return true;
    }
    if get_env("WINGPV_NO_TRAY").as_deref().map(str::trim).is_some_and(|v| {
        matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
    }) {
        return true;
    }
    is_headless_with(get_env, check_unix_display)
}

#[allow(dead_code)]
fn should_skip_tray() -> bool {
    let check_unix_display = cfg!(all(unix, not(target_os = "macos")));
    should_skip_tray_with(|k| std::env::var(k).ok(), cfg!(test), check_unix_display)
}

pub(crate) fn compute_tray_status(
    source: &MonitorSource,
    jobs: &[DaemonJobSummary],
    monitor_error: Option<&str>,
) -> TrayStatus {
    if matches!(source, MonitorSource::Disconnected) {
        return TrayStatus {
            badge: TrayBadgeState::Disconnected,
            tooltip: "WING PhotoVault — 未接続".to_string(),
        };
    }

    if let Some(err) = monitor_error.filter(|s| !s.trim().is_empty()) {
        let brief: String = err.trim().chars().take(80).collect();
        return TrayStatus {
            badge: TrayBadgeState::Attention,
            tooltip: format!("WING PhotoVault — 監視エラー (要確認): {brief}"),
        };
    }

    let (active, queued, attention) = count_job_buckets(jobs);
    if attention > 0 {
        let mut tooltip = format!("WING PhotoVault — 要確認: {attention}");
        if active > 0 || queued > 0 {
            tooltip.push_str(&format!(" (実行中: {active} / 待機中: {queued})"));
        }
        return TrayStatus {
            badge: TrayBadgeState::Attention,
            tooltip,
        };
    }
    if active > 0 || queued > 0 {
        return TrayStatus {
            badge: TrayBadgeState::Running,
            tooltip: format!("WING PhotoVault — 実行中: {active} / 待機中: {queued}"),
        };
    }
    let mode_label = match source {
        MonitorSource::DaemonIpc { .. } => "常駐接続",
        MonitorSource::CliPolling => "CLI 監視",
        MonitorSource::Disconnected => "未接続",
    };
    TrayStatus {
        badge: TrayBadgeState::Idle,
        tooltip: format!("WING PhotoVault — 待機中 ({mode_label})"),
    }
}

/// Generate a crisp 32x32 RGBA tray icon with a colored status badge in the bottom-right corner.
pub(crate) fn render_tray_icon_rgba(badge: TrayBadgeState) -> (Vec<u8>, u32, u32) {
    let size = ICON_SIZE as usize;
    let mut rgba = vec![0u8; size * size * 4];

    let set_px = |buf: &mut [u8], x: usize, y: usize, color: [u8; 4]| {
        if x < size && y < size {
            let i = (y * size + x) * 4;
            buf[i..i + 4].copy_from_slice(&color);
        }
    };

    // Base rounded square (slate blue camera/vault emblem).
    let base = [36u8, 64, 108, 255];
    let frame = [220u8, 232, 248, 255];
    let lens = [70u8, 145, 215, 255];
    for y in 2..30usize {
        for x in 2..30usize {
            let corner = !(5..27).contains(&x) && !(5..27).contains(&y);
            if !corner {
                set_px(&mut rgba, x, y, base);
            }
        }
    }
    // Simple camera/vault lens motif in the center.
    let cx = 14.0f32;
    let cy = 14.5f32;
    for y in 5..24usize {
        for x in 5..24usize {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d2 = dx * dx + dy * dy;
            if (20.0..=36.0).contains(&d2) {
                set_px(&mut rgba, x, y, frame);
            } else if d2 < 20.0 {
                set_px(&mut rgba, x, y, lens);
            }
        }
    }

    // Bottom-right status badge dot with white halo ring.
    let dot_color = match badge {
        TrayBadgeState::Disconnected => [135u8, 145, 160, 255],
        TrayBadgeState::Idle => [40u8, 170, 90, 255],
        TrayBadgeState::Running => [55u8, 150, 235, 255],
        TrayBadgeState::Attention => [225u8, 130, 35, 255],
    };
    let bx = 24.5f32;
    let by = 24.5f32;
    for y in 16..32usize {
        for x in 16..32usize {
            let dx = x as f32 - bx;
            let dy = y as f32 - by;
            let d2 = dx * dx + dy * dy;
            if d2 <= 25.0 {
                set_px(&mut rgba, x, y, dot_color);
            } else if d2 <= 42.25 {
                set_px(&mut rgba, x, y, [255, 255, 255, 255]);
            }
        }
    }

    (rgba, ICON_SIZE, ICON_SIZE)
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) struct TrayController {
    tray_icon: Option<tray_icon::TrayIcon>,
    rx: Option<std::sync::mpsc::Receiver<TrayAction>>,
    last_status: Option<TrayStatus>,
}

#[cfg(any(windows, target_os = "macos"))]
impl TrayController {
    pub(crate) fn inactive() -> Self {
        Self {
            tray_icon: None,
            rx: None,
            last_status: None,
        }
    }

    pub(crate) fn try_new(ctx: egui::Context) -> Self {
        use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
        use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

        if should_skip_tray() {
            return Self::inactive();
        }

        let menu = Menu::new();
        let show_item = MenuItem::new("ウィンドウを表示", true, None);
        let jobs_item = MenuItem::new("ジョブ監視を開く", true, None);
        let sep = PredefinedMenuItem::separator();
        let quit_item = MenuItem::new("Mini UI を終了（ジョブは継続）", true, None);

        let show_id = show_item.id().clone();
        let jobs_id = jobs_item.id().clone();
        let quit_id = quit_item.id().clone();

        if menu
            .append_items(&[&show_item, &jobs_item, &sep, &quit_item])
            .is_err()
        {
            return Self::inactive();
        }

        let initial_status = TrayStatus {
            badge: TrayBadgeState::Disconnected,
            tooltip: "WING PhotoVault — 未接続".to_string(),
        };
        let (rgba, w, h) = render_tray_icon_rgba(initial_status.badge);
        let Ok(icon) = Icon::from_rgba(rgba, w, h) else {
            return Self::inactive();
        };

        let tray_icon = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(&initial_status.tooltip)
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .build()
        {
            Ok(t) => t,
            Err(err) => {
                eprintln!("タスクトレイの初期化をスキップしました: {err}");
                return Self::inactive();
            }
        };

        let (tx, rx) = std::sync::mpsc::channel();
        let tx_menu = tx.clone();
        let ctx_menu = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: tray_icon::menu::MenuEvent| {
            let action = if event.id == show_id {
                Some(TrayAction::ShowWindow)
            } else if event.id == jobs_id {
                Some(TrayAction::OpenJobs)
            } else if event.id == quit_id {
                Some(TrayAction::QuitApp)
            } else {
                None
            };
            if let Some(act) = action {
                let _ = tx_menu.send(act);
                if matches!(act, TrayAction::ShowWindow | TrayAction::OpenJobs) {
                    ctx_menu.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx_menu.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                ctx_menu.request_repaint();
            }
        }));

        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let activate = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if activate {
                let _ = tx.send(TrayAction::ShowWindow);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.request_repaint();
            }
        }));

        Self {
            tray_icon: Some(tray_icon),
            rx: Some(rx),
            last_status: Some(initial_status),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.tray_icon.is_some()
    }

    pub(crate) fn update_status(&mut self, status: &TrayStatus) {
        if self.last_status.as_ref() == Some(status) {
            return;
        }
        let Some(tray) = self.tray_icon.as_ref() else {
            return;
        };
        if let Err(err) = tray.set_tooltip(Some(&status.tooltip)) {
            eprintln!("タスクトレイ tooltip 更新に失敗しました: {err}");
        }
        let badge_changed = self
            .last_status
            .as_ref()
            .is_none_or(|prev| prev.badge != status.badge);
        if badge_changed {
            let (rgba, w, h) = render_tray_icon_rgba(status.badge);
            if let Ok(icon) = tray_icon::Icon::from_rgba(rgba, w, h) {
                if let Err(err) = tray.set_icon(Some(icon)) {
                    eprintln!("タスクトレイアイコン更新に失敗しました: {err}");
                }
            }
        }
        self.last_status = Some(status.clone());
    }

    pub(crate) fn drain_actions(&self) -> Vec<TrayAction> {
        let Some(rx) = self.rx.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Ok(act) = rx.try_recv() {
            out.push(act);
        }
        out
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) struct TrayController;

#[cfg(not(any(windows, target_os = "macos")))]
impl TrayController {
    pub(crate) fn inactive() -> Self {
        Self
    }

    pub(crate) fn try_new(_ctx: egui::Context) -> Self {
        Self
    }

    pub(crate) fn is_active(&self) -> bool {
        false
    }

    pub(crate) fn update_status(&mut self, _status: &TrayStatus) {}

    pub(crate) fn drain_actions(&self) -> Vec<TrayAction> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests;
