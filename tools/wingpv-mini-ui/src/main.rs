#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

const CLI_PROTOCOL_ARG: &str = "--mini-ui-protocol=2";

mod app;
mod check_model;
mod config_model;
mod jobs_model;
mod notifier;
mod runner;
mod setup_view;
mod single_instance;
mod tray;
mod ui_common;
mod views;

use std::fs;

use eframe::egui;

use crate::app::WingUiApp;

fn main() -> eframe::Result<()> {
    let _instance_guard = match single_instance::SingleInstanceGuard::acquire_default() {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("{err}");
            if !notifier::is_headless_environment() {
                let _ = rfd::MessageDialog::new()
                    .set_title("WING PhotoVault")
                    .set_description(err.to_string())
                    .set_level(rfd::MessageLevel::Info)
                    .show();
            }
            return Ok(());
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("WING PhotoVault")
            .with_inner_size([1200.0, 820.0])
            .with_min_inner_size([920.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "WING PhotoVault",
        options,
        Box::new(|cc| {
            configure_japanese_fonts(&cc.egui_ctx);
            let tray = tray::TrayController::try_new(cc.egui_ctx.clone());
            Ok(Box::new(WingUiApp::new().with_tray(tray)))
        }),
    )
}

fn configure_japanese_fonts(ctx: &egui::Context) {
    let proportional_candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\YuGothM.ttc",
            r"C:\Windows\Fonts\meiryo.ttc",
            r"C:\Windows\Fonts\YuGothR.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/local/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        ]
    };

    let monospace_candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\BIZ-UDGothicR.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
            r"C:\Windows\Fonts\meiryo.ttc",
            r"C:\Windows\Fonts\YuGothM.ttc",
        ]
    } else {
        proportional_candidates
    };

    let mut fonts = egui::FontDefinitions::default();
    let mut loaded_any = false;

    for path in proportional_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts.font_data.insert(
                "jp_proportional".to_owned(),
                egui::FontData::from_owned(bytes),
            );
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "jp_proportional".to_owned());
            }
            loaded_any = true;
            break;
        }
    }

    for path in monospace_candidates {
        if let Ok(bytes) = fs::read(path) {
            fonts.font_data.insert(
                "jp_monospace".to_owned(),
                egui::FontData::from_owned(bytes),
            );
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                family.insert(0, "jp_monospace".to_owned());
            }
            loaded_any = true;
            break;
        }
    }

    if loaded_any {
        ctx.set_fonts(fonts);
    }
}

#[cfg(test)]
mod context_tests;
