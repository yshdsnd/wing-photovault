use super::*;
use tempfile::tempdir;

/// Reference 2-stage XDG Desktop Entry `Exec=` parser to verify round-trip escaping fidelity.
fn unescape_desktop_string(input: &str) -> String {
    let mut out = String::new();
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('s') => out.push(' '),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_desktop_exec_argv(exec_line_in_file: &str) -> Vec<String> {
    let unescaped = unescape_desktop_string(exec_line_in_file);
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    let mut chars = unescaped.chars();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                in_quotes = false;
            } else if ch == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if ch == '%' {
                if let Some('%') = chars.next() {
                    cur.push('%');
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
            has_token = true;
        } else if ch.is_whitespace() {
            if has_token {
                args.push(std::mem::take(&mut cur));
                has_token = false;
            }
        } else {
            has_token = true;
            cur.push(ch);
        }
    }
    if has_token {
        args.push(cur);
    }
    args
}

#[test]
fn entry_id_is_deterministic_validation_works_and_path_rejects_control_chars() {
    let a = entry_id_for_config("/vault/wing-photovault.toml");
    let b = entry_id_for_config("/vault/wing-photovault.toml");
    let c = entry_id_for_config("/other/wing-photovault.toml");
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(a.starts_with("wingpv-daemon-"));
    assert_eq!(a.len(), "wingpv-daemon-".len() + 12);

    assert_eq!(validate_entry_id(&a).unwrap(), a);
    assert!(validate_entry_id("bad-prefix-1234").is_err());
    assert!(validate_entry_id("wingpv-daemon-").is_err());
    assert!(validate_entry_id("wingpv-daemon-../etc").is_err());
    assert!(validate_entry_id("wingpv-daemon-a/b").is_err());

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

    let parent_with_run = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\run\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce\r\n";
    let parent_without_run = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce\r\n";
    assert!(reg_query_lists_subkey(
        parent_with_run,
        r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run"
    ));
    assert!(!reg_query_lists_subkey(
        parent_without_run,
        r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run"
    ));
}

#[test]
fn macos_plist_and_xdg_desktop_roundtrip_two_stage_escaping() {
    let argv = vec![
        "/Applications/My App & Tool/wingpv".to_string(),
        "--config".to_string(),
        "/Users/a<b\"'c/back\\slash/$HOME/100%/`tick`/wing-photovault.toml".to_string(),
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

    let exec_line = desktop
        .lines()
        .find_map(|l| l.strip_prefix("Exec="))
        .expect("Exec line present");
    // Literal backslash must be encoded as 4 backslashes in the file (two-stage escaping).
    assert!(
        exec_line.contains(r"back\\\\slash"),
        "expected 4 backslashes in desktop Exec line, got: {exec_line}"
    );
    let parsed = parse_desktop_exec_argv(exec_line);
    assert_eq!(parsed, argv);
}

#[test]
fn file_artifact_lifecycle_atomic_replace_and_special_file_rejection() {
    let dir = tempdir().unwrap();
    let artifact = dir.path().join("nested").join("wingpv.desktop");
    let content = "[Desktop Entry]\nExec=\"/bin/wingpv\"\n";
    let alt_content = "[Desktop Entry]\nExec=\"/other/wingpv\"\n";

    let st0 = status_file_artifact("unix", "id1", &artifact, Some(content), "cmd").unwrap();
    assert!(!st0.installed);
    assert!(!st0.matches_expected);
    assert!(!artifact.exists());

    let dry_in = install_file_artifact("unix", "id1", &artifact, content, "cmd", true).unwrap();
    assert!(dry_in.dry_run);
    assert!(!dry_in.changed);
    assert!(!dry_in.installed);
    assert!(!artifact.exists());

    let real_in = install_file_artifact("unix", "id1", &artifact, content, "cmd", false).unwrap();
    assert!(!real_in.dry_run);
    assert!(real_in.changed);
    assert!(real_in.installed);
    assert!(real_in.matches_expected);
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), content);

    // Atomic replacement leaves no stray temp files behind.
    let updated =
        install_file_artifact("unix", "id1", &artifact, alt_content, "cmd2", false).unwrap();
    assert!(updated.changed);
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), alt_content);
    let entries: Vec<_> = std::fs::read_dir(artifact.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["wingpv.desktop".to_string()]);

    let st_match = status_file_artifact("unix", "id1", &artifact, Some(alt_content), "cmd2").unwrap();
    assert!(st_match.installed);
    assert!(st_match.matches_expected);

    let st_mismatch = status_file_artifact("unix", "id1", &artifact, Some(content), "cmd").unwrap();
    assert!(st_mismatch.installed);
    assert!(!st_mismatch.matches_expected);

    let st_no_expected = status_file_artifact("unix", "id1", &artifact, None, "").unwrap();
    assert!(st_no_expected.installed);
    assert!(!st_no_expected.matches_expected);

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

    // Directory at destination must be refused Fail Closed.
    let dir_target = dir.path().join("dir_target.desktop");
    std::fs::create_dir_all(&dir_target).unwrap();
    assert!(status_file_artifact("unix", "id1", &dir_target, None, "").is_err());
    assert!(install_file_artifact("unix", "id1", &dir_target, content, "cmd", false).is_err());
    assert!(uninstall_file_artifact("unix", "id1", &dir_target, "cmd", false).is_err());
    assert!(dir_target.is_dir());
}

#[cfg(unix)]
#[test]
fn file_artifact_rejects_symlink_and_preserves_target() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, "KEEP-ME").unwrap();

    let link_path = dir.path().join("wingpv-daemon-test.desktop");
    symlink(&victim, &link_path).unwrap();

    assert!(status_file_artifact("unix", "id1", &link_path, None, "").is_err());
    assert!(install_file_artifact(
        "unix",
        "id1",
        &link_path,
        "[Desktop Entry]\nExec=x\n",
        "x",
        false
    )
    .is_err());
    assert!(uninstall_file_artifact("unix", "id1", &link_path, "x", false).is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "KEEP-ME");
    assert!(std::fs::symlink_metadata(&link_path)
        .unwrap()
        .file_type()
        .is_symlink());
}
