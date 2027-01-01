use std::path::PathBuf;

use crate::config::{RemoteScanBinaryKind, RemoteScanConfig, StorageConfig};
use crate::model::{AccessMode, BackupMode, HashAlgorithm, MediaType, StorageTier};

use super::{
    build_ssh_invocation, posix_shell_quote, validate_remote_scan_config, RemoteScanOverrides,
};

fn mk_remote_storage(rc: RemoteScanConfig) -> StorageConfig {
    StorageConfig {
        id: "nas_saturn".into(),
        root: PathBuf::from(r"\\nas\photos"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-saturn".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![PathBuf::from("Export")],
        remote_scan: Some(rc),
    }
}

fn base_rc() -> RemoteScanConfig {
    RemoteScanConfig {
        ssh_host: "saturn.local".into(),
        ssh_port: Some(2222),
        ssh_user: Some("wingscan".into()),
        identity_file: Some(PathBuf::from("/home/u/.ssh/id_ed25519")),
        known_hosts_file: Some(PathBuf::from("/home/u/.ssh/known_hosts")),
        binary_kind: RemoteScanBinaryKind::WingpvAgent,
        remote_bin: "/opt/wing/bin/wingpv-agent".into(),
        remote_root: "/volume1/Photos".into(),
        remote_state_cache: Some("/var/cache/wing/saturn.tsv".into()),
        changed_since: Some("7d".into()),
        native_exif: true,
        cooldown_every: 200,
        cooldown_secs: 2,
        connect_timeout_secs: Some(10),
    }
}

#[test]
fn posix_shell_quote_neutralizes_metacharacters_and_rejects_control_chars() {
    assert_eq!(
        posix_shell_quote("/volume1/Photos; rm -rf /").unwrap(),
        "'/volume1/Photos; rm -rf /'"
    );
    assert_eq!(
        posix_shell_quote("$(id) `uname` $HOME").unwrap(),
        "'$(id) `uname` $HOME'"
    );
    assert_eq!(posix_shell_quote("a'b").unwrap(), "'a'\\''b'");
    assert!(posix_shell_quote("bad\nline").is_err());
    assert!(posix_shell_quote("bad\rline").is_err());
    assert!(posix_shell_quote("bad\0nul").is_err());
}

#[test]
fn build_ssh_invocation_enforces_hardening_flags_and_wingpv_agent_args() {
    let st = mk_remote_storage(base_rc());
    let inv = build_ssh_invocation(
        &st,
        HashAlgorithm::Blake3,
        "job-123",
        &RemoteScanOverrides {
            max_files: Some(50),
            ..Default::default()
        },
    )
    .expect("valid ssh invocation");

    for flag in [
        "-T",
        "-x",
        "-a",
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        "ClearAllForwardings=yes",
        "ConnectTimeout=10",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        "IdentitiesOnly=yes",
        "-i",
        "/home/u/.ssh/id_ed25519",
        "UserKnownHostsFile=/home/u/.ssh/known_hosts",
        "-p",
        "2222",
    ] {
        assert!(inv.args.iter().any(|a| a == flag), "missing {flag}: {:?}", inv.args);
    }
    // When remote_state_cache is set, `-n` is omitted so stdin can carry ACK\n.
    assert!(
        !inv.args.iter().any(|a| a == "-n"),
        "expected -n omitted with remote_state_cache: {:?}",
        inv.args
    );

    let dd_pos = inv.args.iter().position(|a| a == "--").expect("-- separator");
    assert_eq!(inv.args[dd_pos + 1], "wingscan@saturn.local");
    assert_eq!(inv.args[dd_pos + 2], inv.remote_command);

    assert!(inv.remote_command.contains("'/opt/wing/bin/wingpv-agent'"));
    assert!(inv.remote_command.contains("'--progress-format' 'jsonl'"));
    assert!(inv.remote_command.contains("'--job-id' 'job-123'"));
    assert!(inv.remote_command.contains("'--native-exif'"));
    assert!(inv.remote_command.contains("'--cooldown-every' '200' '--cooldown-secs' '2'"));
    assert!(inv
        .remote_command
        .contains("'--state-cache' '/var/cache/wing/saturn.tsv' '--wait-cache-ack'"));
    assert!(inv.remote_command.contains("'--changed-since' '7d'"));
    assert!(inv.remote_command.contains("'--max-files' '50'"));
    assert!(inv.remote_command.contains("'--exclude' 'Export'"));
    assert!(inv.remote_command.ends_with("'--' '/volume1/Photos'"));
}

#[test]
fn build_ssh_invocation_supports_wingpv_binary_kind() {
    let mut rc = base_rc();
    rc.binary_kind = RemoteScanBinaryKind::Wingpv;
    rc.remote_bin = "wingpv".into();
    rc.native_exif = false;
    rc.remote_state_cache = None;
    rc.changed_since = None;
    rc.cooldown_every = 0;
    rc.cooldown_secs = 0;
    let st = mk_remote_storage(rc);

    let inv = build_ssh_invocation(
        &st,
        HashAlgorithm::Sha256,
        "job-456",
        &RemoteScanOverrides::default(),
    )
    .expect("valid wingpv invocation");

    assert!(inv
        .remote_command
        .starts_with("'wingpv' '--no-pager' '--no-color' 'manifest' 'emit'"));
    assert!(inv.remote_command.contains("'--hash' 'sha256'"));
    assert!(inv.args.iter().any(|a| a == "-n"), "expected -n without state cache: {:?}", inv.args);
    assert!(!inv.remote_command.contains("--wait-cache-ack"));
    assert!(!inv.remote_command.contains("--progress-format"));
    assert!(!inv.remote_command.contains("--native-exif"));
}

#[test]
fn validate_remote_scan_config_rejects_unsafe_inputs() {
    let mut bad_host = base_rc();
    bad_host.ssh_host = "-oProxyCommand=evil".into();
    assert!(validate_remote_scan_config("nas", &bad_host).is_err());

    let mut host_with_at = base_rc();
    host_with_at.ssh_host = "root@saturn.local".into();
    assert!(validate_remote_scan_config("nas", &host_with_at).is_err());

    let mut bad_user = base_rc();
    bad_user.ssh_user = Some("root;id".into());
    assert!(validate_remote_scan_config("nas", &bad_user).is_ok()); // quoted safely, no whitespace
    bad_user.ssh_user = Some("bad user".into());
    assert!(validate_remote_scan_config("nas", &bad_user).is_err());

    let mut bad_port = base_rc();
    bad_port.ssh_port = Some(0);
    assert!(validate_remote_scan_config("nas", &bad_port).is_err());

    let mut rel_root = base_rc();
    rel_root.remote_root = "volume1/Photos".into();
    assert!(validate_remote_scan_config("nas", &rel_root).is_err());

    let mut trav_root = base_rc();
    trav_root.remote_root = "/volume1/../etc".into();
    assert!(validate_remote_scan_config("nas", &trav_root).is_err());

    let mut trav_cache = base_rc();
    trav_cache.remote_state_cache = Some("/tmp/../bad.tsv".into());
    assert!(validate_remote_scan_config("nas", &trav_cache).is_err());

    let mut bad_timeout = base_rc();
    bad_timeout.connect_timeout_secs = Some(999);
    assert!(validate_remote_scan_config("nas", &bad_timeout).is_err());

    let mut bad_since = base_rc();
    bad_since.changed_since = Some("not-a-date".into());
    assert!(validate_remote_scan_config("nas", &bad_since).is_err());
}

#[test]
fn build_ssh_invocation_quotes_injection_attempts_in_remote_root() {
    let mut rc = base_rc();
    rc.remote_root = "/volume1/Photos'; $(touch /tmp/pwned) #".into();
    let st = mk_remote_storage(rc);
    let inv = build_ssh_invocation(
        &st,
        HashAlgorithm::Blake3,
        "job-sec",
        &RemoteScanOverrides::default(),
    )
    .expect("quotes safely");
    assert!(inv
        .remote_command
        .ends_with("'--' '/volume1/Photos'\\''; $(touch /tmp/pwned) #'"));
}
