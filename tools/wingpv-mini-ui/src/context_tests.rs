use super::*;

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
