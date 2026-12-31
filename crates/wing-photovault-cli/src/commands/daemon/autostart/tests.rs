use super::*;
use tempfile::tempdir;

#[test]
fn entry_id_is_deterministic_and_path_validation_rejects_control_chars() {
    let a = entry_id_for_config("/vault/wing-photovault.toml");
    let b = entry_id_for_config("/vault/wing-photovault.toml");
    let c = entry_id_for_config("/other/wing-photovault.toml");
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.starts_with("wingpv-daemon-"));
    assert_eq!(a.len(), "wingpv-daemon-".len() + 12);

    assert!(validate_autostart_path("config", "").is_err());
    assert!(validate_autostart_path("config", "a\0b").is_err());
    assert!(validate_autostart_path("config", "a\nb").is_err());
    assert!(validate_autostart_path("config", "a\rb").is_err());
    if cfg!(windows) {
        assert!(validate_autostart_path("config", "a\"b").is_err());
    }
}

#[test]
fn windows_run_command_formatting_and_reg_query_parsing() {
    let with_resume =
        format_windows_run_command(r"C:\bin\wingpv.exe", r"C:\vault\wing-photovault.toml", true);
    assert_eq!(
        with_resume,
        r#""C:\bin\wingpv.exe" --config "C:\vault\wing-photovault.toml" daemon run --resume-interrupted"#
    );
    let without_resume =
        format_windows_run_command(r"C:\bin\wingpv.exe", r"C:\vault\wing-photovault.toml", false);
    assert!(!without_resume.contains("--resume-interrupted"));

    let sample_stdout = format!(
        "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    wingpv-daemon-abc123def456    REG_SZ    {with_resume}\r\n    wingpv-daemon-abc123def456-extra    REG_SZ    wrong\r\n"
    );
    assert_eq!(
        parse_reg_query_value(&sample_stdout, "wingpv-daemon-abc123def456").as_deref(),
        Some(with_resume.as_str())
    );
    assert_eq!(
        parse_reg_query_value(&sample_stdout, "wingpv-daemon-missing"),
        None
    );
}

#[test]
fn macos_plist_and_xdg_desktop_render_safely_with_escaping() {
    let argv = vec![
        "/Applications/My App & Tool/wingpv".to_string(),
        "--config".to_string(),
        "/Users/a<b\"'c/wing-photovault.toml".to_string(),
        "daemon".to_string(),
        "run".to_string(),
        "--resume-interrupted".to_string(),
    ];
    let plist = render_macos_plist("wingpv-daemon-112233445566", &argv);
    assert!(plist.contains("<string>io.wingphotovault.wingpv-daemon-112233445566</string>"));
    assert!(plist.contains("My App &amp; Tool/wingpv"));
    assert!(plist.contains("a&lt;b&quot;&apos;c"));
    assert!(plist.contains("<string>--resume-interrupted</string>"));
    assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));

    let desktop = render_xdg_desktop("wingpv-daemon-112233445566", &argv);
    assert!(desktop.contains("Type=Application"));
    assert!(desktop.contains("Name=WING PhotoVault Daemon (wingpv-daemon-112233445566)"));
    assert!(desktop.contains("\"/Applications/My App & Tool/wingpv\""));
    assert!(desktop.contains("\"/Users/a<b\\\"'c/wing-photovault.toml\""));
    assert!(desktop.contains("\"--resume-interrupted\""));

    let desktop_dollar = render_xdg_desktop(
        "wingpv-daemon-112233445566",
        &["/bin/wingpv".to_string(), "--config".to_string(), "/tmp/$HOME/100%/cfg.toml".to_string()],
    );
    assert!(desktop_dollar.contains("\\$HOME/100%%/cfg.toml"));
}

#[test]
fn file_artifact_lifecycle_and_dry_run_purity() {
    let dir = tempdir().unwrap();
    let artifact = dir.path().join("nested").join("wingpv.desktop");
    let content = "[Desktop Entry]\nExec=\"/bin/wingpv\"\n";
    let alt_content = "[Desktop Entry]\nExec=\"/other/wingpv\"\n";

    let st0 = status_file_artifact("unix", "id1", &artifact, content, "cmd").unwrap();
    assert!(!st0.installed);
    assert!(!st0.matches_expected);
    assert!(!artifact.exists());

    let dry_in =
        install_file_artifact("unix", "id1", &artifact, content, "cmd", true).unwrap();
    assert!(dry_in.dry_run);
    assert!(!dry_in.changed);
    assert!(!dry_in.installed);
    assert!(!artifact.exists());

    let real_in =
        install_file_artifact("unix", "id1", &artifact, content, "cmd", false).unwrap();
    assert!(!real_in.dry_run);
    assert!(real_in.changed);
    assert!(real_in.installed);
    assert!(real_in.matches_expected);
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), content);

    let st_match = status_file_artifact("unix", "id1", &artifact, content, "cmd").unwrap();
    assert!(st_match.installed);
    assert!(st_match.matches_expected);

    let st_mismatch = status_file_artifact("unix", "id1", &artifact, alt_content, "cmd").unwrap();
    assert!(st_mismatch.installed);
    assert!(!st_mismatch.matches_expected);

    let dry_un = uninstall_file_artifact("unix", "id1", &artifact, "cmd", true).unwrap();
    assert!(dry_un.dry_run);
    assert!(!dry_un.changed);
    assert!(dry_un.installed);
    assert!(artifact.exists());

    let real_un = uninstall_file_artifact("unix", "id1", &artifact, "cmd", false).unwrap();
    assert!(real_un.changed);
    assert!(!real_un.installed);
    assert!(!artifact.exists());

    let real_un2 = uninstall_file_artifact("unix", "id1", &artifact, "cmd", false).unwrap();
    assert!(!real_un2.changed);
    assert!(!real_un2.installed);
}
