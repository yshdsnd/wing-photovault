mod common;

use std::fs;

use common::TestVault;
use wing_photovault_db::JobsDatabase;

#[test]
fn manifest_remote_scan_dry_run_is_pure_and_shows_hardened_ssh_args() {
    let vault = TestVault::new("manifest-remote-scan-dry-run");
    let toml_append = r#"
[[storages]]
id = "nas_remote"
root = "/nonexistent/smb/mount"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"

[storages.remote_scan]
ssh_host = "saturn.local"
ssh_port = 2222
ssh_user = "wingscan"
binary_kind = "wingpv_agent"
remote_bin = "/opt/wing/bin/wingpv-agent"
remote_root = "/volume1/Photos"
changed_since = "7d"
native_exif = true
cooldown_every = 100
cooldown_secs = 2
"#;
    let mut cfg = fs::read_to_string(&vault.config_path).unwrap();
    cfg.push_str(toml_append);
    fs::write(&vault.config_path, cfg).unwrap();

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    assert!(!jobs_path.exists());

    let preview = vault.run_json(&[
        "manifest",
        "remote-scan",
        "nas_remote",
        "--dry-run",
        "--max-files",
        "25",
    ]);
    assert_eq!(preview["dry_run"], true, "preview={preview}");
    assert_eq!(preview["storage_id"], "nas_remote", "preview={preview}");
    assert_eq!(preview["ssh_program"], "ssh", "preview={preview}");

    let args: Vec<&str> = preview["ssh_args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for expected in [
        "-T",
        "-x",
        "-a",
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        "ClearAllForwardings=yes",
        "wingscan@saturn.local",
        "--",
    ] {
        assert!(args.contains(&expected), "missing {expected} in {args:?}");
    }
    let remote_cmd = preview["remote_command"].as_str().unwrap();
    assert!(remote_cmd.contains("'--progress-format' 'jsonl'"), "cmd={remote_cmd}");
    assert!(remote_cmd.contains("'--max-files' '25'"), "cmd={remote_cmd}");
    assert!(remote_cmd.ends_with("'--' '/volume1/Photos'"), "cmd={remote_cmd}");

    // Dry-run must never create jobs.db.
    assert!(!jobs_path.exists(), "dry-run must not create jobs.db");

    // Overflowing CLI --changed-since override must fail cleanly without panic.
    let bad_override = vault.run(&[
        "manifest",
        "remote-scan",
        "nas_remote",
        "--dry-run",
        "--changed-since",
        "1000000000d",
    ]);
    assert!(!bad_override.status.success(), "overflowing CLI override must fail");
    let stderr = String::from_utf8_lossy(&bad_override.stderr);
    assert!(
        !stderr.contains("panicked"),
        "must not panic on overflowing --changed-since: {stderr}"
    );
}

#[test]
fn manifest_remote_scan_rejects_unconfigured_storage_and_traversal_config() {
    let vault = TestVault::new("manifest-remote-scan-fail-closed");

    // Storage exists without [storages.remote_scan] -> fail closed.
    let no_rc = vault.run(&["manifest", "remote-scan", "nas_ext_ro", "--dry-run"]);
    assert!(!no_rc.status.success(), "expected failure without remote_scan");

    // Invalid traversal in remote_root -> Config::load fails closed.
    let mut cfg = fs::read_to_string(&vault.config_path).unwrap();
    cfg.push_str(
        r#"
[[storages]]
id = "nas_bad"
root = "/nonexistent/bad"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"

[storages.remote_scan]
ssh_host = "saturn.local"
remote_bin = "wingpv-agent"
remote_root = "/volume1/../etc"
"#,
    );
    fs::write(&vault.config_path, cfg).unwrap();

    let bad = vault.run(&["manifest", "remote-scan", "nas_bad", "--dry-run"]);
    assert!(!bad.status.success(), "expected failure on traversal path");

    // Overflowing changed_since in TOML must fail cleanly without panic.
    let mut cfg_overflow = fs::read_to_string(&vault.config_path).unwrap();
    cfg_overflow = cfg_overflow.replace(
        "remote_root = \"/volume1/../etc\"",
        "remote_root = \"/volume1/Photos\"\nchanged_since = \"1000000000d\"",
    );
    fs::write(&vault.config_path, cfg_overflow).unwrap();
    let bad_toml = vault.run(&["manifest", "remote-scan", "nas_bad", "--dry-run"]);
    assert!(!bad_toml.status.success(), "overflowing TOML changed_since must fail");
    let stderr = String::from_utf8_lossy(&bad_toml.stderr);
    assert!(
        !stderr.contains("panicked"),
        "must not panic on overflowing TOML changed_since: {stderr}"
    );
}
