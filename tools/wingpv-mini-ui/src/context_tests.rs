use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use eframe::egui;

use crate::app::{ActiveView, OrganizeSection, WingUiApp};
use crate::config_model::StorageDraft;
use crate::runner::StatsCategoryUi;
use crate::views;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wingpv-mini-ui-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn path_round_trip_cannot_reuse_confirmation() {
    let config = PathBuf::from("not-created-e4.toml");
    let mut app = WingUiApp::with_config_path(config.clone());
    let original = app.wingpv_bin.clone();
    for (cfg, bin) in [
        (config.clone(), PathBuf::from("other-cli")),
        (PathBuf::from("other-config.toml"), original.clone()),
    ] {
        app.preview_config = Some((original.clone(), vec![]));
        app.confirmed_preview_key = Some("backup".into());
        app.set_paths(cfg, bin);
        app.set_paths(config.clone(), original.clone());
        assert!(app.preview_config.is_none());
        assert!(app.confirmed_preview_key.is_none());
    }
}

#[test]
fn initial_view_and_config_dirty_invalidate_preview_and_block_cli_launch() {
    let dir = TestTempDir::new("dirty");
    let missing_cfg = dir.path().join("missing.toml");
    let mut missing_app = WingUiApp::with_config_path(missing_cfg);
    assert_eq!(missing_app.view, ActiveView::Setup);
    assert!(!missing_app.ensure_config_ready());

    // Create a valid config file
    let valid_cfg = dir.path().join("wing-photovault.toml");
    let mut app = WingUiApp::with_config_path(valid_cfg.clone());
    app.draft.host_id = "pc1".into();
    app.draft.host_name = "PC 1".into();
    app.draft.db_path = dir.path().join("vault.db").to_string_lossy().into_owned();
    let mut st = StorageDraft::new_managed(1);
    st.id = "hot".into();
    st.root = dir.path().join("photos").to_string_lossy().into_owned();
    app.draft.storages.push(st);
    assert!(app.save_to_path(valid_cfg.clone()));

    let mut loaded = WingUiApp::with_config_path(valid_cfg.clone());
    assert_eq!(loaded.view, ActiveView::Home);
    assert!(!loaded.dirty);
    assert!(loaded.ensure_config_ready());

    // Unsaved edits block CLI launch and invalidate preview
    loaded.dirty = true;
    assert!(!loaded.ensure_config_ready());
    assert!(!loaded.is_preview_valid("backup|x"));

    // External modification of config file invalidates saved preview snapshot
    loaded.dirty = false;
    loaded.preview_config = Some((loaded.wingpv_bin.clone(), b"old-bytes".to_vec()));
    assert!(!loaded.is_preview_valid("backup|x"));
}

#[test]
fn save_to_path_invalidates_preview_and_clears_dirty_while_preserving_view_state() {
    let dir = TestTempDir::new("dirty");
    let cfg_path = dir.path().join("wing-photovault.toml");
    let mut app = WingUiApp::with_config_path(cfg_path.clone());
    app.view = ActiveView::Organize;
    app.organize_section = OrganizeSection::VerifyIntegrity;
    app.draft.host_id = "pc1".into();
    app.draft.host_name = "PC 1".into();
    app.draft.db_path = dir.path().join("vault.db").to_string_lossy().into_owned();
    let mut st = StorageDraft::new_managed(1);
    st.id = "hot".into();
    st.root = dir.path().join("photos").to_string_lossy().into_owned();
    app.draft.storages.push(st);
    app.dirty = true;
    app.confirmed_preview_key = Some("verify|preview".into());
    app.preview_config = Some((app.wingpv_bin.clone(), b"before".to_vec()));

    assert!(app.save_to_path(cfg_path.clone()));
    assert!(!app.dirty);
    assert!(app.confirmed_preview_key.is_none());
    assert!(app.preview_config.is_none());
    assert_eq!(app.view, ActiveView::Organize);
    assert_eq!(app.organize_section, OrganizeSection::VerifyIntegrity);
    assert!(fs::read_to_string(&cfg_path).unwrap().contains("hot"));
}

#[test]
fn recommended_actions_switch_view_and_preserve_target_parameters() {
    let dir = TestTempDir::new("dirty");
    let cfg_path = dir.path().join("not-saved.toml");
    let mut app = WingUiApp::with_config_path(cfg_path);
    let ctx = egui::Context::default();

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv backup");
    assert_eq!(app.view, ActiveView::Backup);

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv find --unbacked");
    assert_eq!(app.view, ActiveView::FindExport);
    assert!(app.find_params.unbacked);
    assert_eq!(app.find_params.limit, "100");

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv find --presence missing");
    assert_eq!(app.view, ActiveView::FindExport);
    assert_eq!(app.find_params.presence, "missing");

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv journal --state failed");
    assert_eq!(app.view, ActiveView::Expert);
    assert_eq!(app.journal_params.state, "failed");

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv journal --recover");
    assert_eq!(app.view, ActiveView::Organize);
    assert_eq!(app.organize_section, OrganizeSection::RecoverJournal);

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv journal --incomplete");
    assert_eq!(app.view, ActiveView::Expert);
    assert!(app.journal_params.incomplete);

    views::home::trigger_recommended_action(&mut app, &ctx, "wingpv stats storage --coverage");
    assert_eq!(app.view, ActiveView::Expert);
    assert_eq!(app.stats_params.category, StatsCategoryUi::Storage);
    assert!(app.stats_params.storage.coverage);
}
