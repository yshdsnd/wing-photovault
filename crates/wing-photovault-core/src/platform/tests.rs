use super::*;

#[cfg(windows)]
#[test]
fn free_space_accepts_relative_output_directories() {
    for dir in [".", "../wing-photovault-core"] {
        assert!(available_disk_bytes(Path::new(dir)).is_some(), "{dir}");
    }
}

#[test]
fn detects_network_paths_and_suggests_tokens() {
    assert!(looks_like_network_path(Path::new(r"\\eagle.local\yoshi\Pictures")));
    assert!(looks_like_network_path(Path::new("//saturn/Public/Photo")));
    assert!(!looks_like_network_path(Path::new(r"J:\Users\yshd\Pictures")));

    assert_eq!(
        suggest_path_token(Path::new(r"\\eagle.local\yoshi\Pictures")),
        "eagle"
    );
    assert_eq!(suggest_path_token(Path::new(r"J:\Users\yshd\Pictures")), "j");
    assert_eq!(suggest_path_token(Path::new("/mnt/photo-archive")), "photo_archive");
}

#[test]
fn resolves_config_path_in_standard_precedence_order() {
    let dir = tempfile::tempdir().unwrap();
    let cwd_cfg = dir.path().join("cwd.toml");
    let prod_cfg = dir.path().join("prod.toml");
    let cli_cfg = dir.path().join("cli.toml");
    let env_cfg = dir.path().join("env.toml");

    // 5. Neither exists -> fallback to cwd_candidate
    assert_eq!(
        resolve_config_path_with(None, None, &cwd_cfg, Some(&prod_cfg)),
        cwd_cfg
    );

    // 4. Only prod exists -> pick prod
    std::fs::write(&prod_cfg, "").unwrap();
    assert_eq!(
        resolve_config_path_with(None, None, &cwd_cfg, Some(&prod_cfg)),
        prod_cfg
    );

    // 3. Both cwd and prod exist -> cwd wins (dev isolation)
    std::fs::write(&cwd_cfg, "").unwrap();
    assert_eq!(
        resolve_config_path_with(None, None, &cwd_cfg, Some(&prod_cfg)),
        cwd_cfg
    );

    // 2. WINGPV_CONFIG beats cwd & prod
    assert_eq!(
        resolve_config_path_with(None, Some(env_cfg.as_os_str()), &cwd_cfg, Some(&prod_cfg)),
        env_cfg
    );

    // 1. Explicit --config beats everything
    assert_eq!(
        resolve_config_path_with(
            Some(&cli_cfg),
            Some(env_cfg.as_os_str()),
            &cwd_cfg,
            Some(&prod_cfg)
        ),
        cli_cfg
    );
}
