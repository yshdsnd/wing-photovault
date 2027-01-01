//! Hardened SSH invocation builder and validation for remote NAS local scans (Phase 6-7).
//!
//! Enforces:
//! - Direct argument arrays (no local shell invocation).
//! - Mandatory OpenSSH hardening flags (`BatchMode=yes`, `StrictHostKeyChecking=yes`,
//!   `ClearAllForwardings=yes`, `ConnectTimeout`, `ServerAliveInterval`, `ServerAliveCountMax`,
//!   `-n`, `-T`, `-x`, `-a`).
//! - Strict input validation rejecting leading `-`, whitespace/control chars, relative remote paths,
//!   and `..` traversal segments.
//! - POSIX single-quote escaping on every token inside the remote command string.

use crate::config::{RemoteScanBinaryKind, RemoteScanConfig, StorageConfig};
use crate::manifest_emit::parse_changed_since_ns;
use crate::model::HashAlgorithm;

/// Default SSH connection timeout (seconds) when `remote_scan.connect_timeout_secs` is omitted.
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u32 = 15;

/// Optional per-run overrides supplied via `wingpv manifest remote-scan`.
#[derive(Debug, Clone, Default)]
pub struct RemoteScanOverrides {
    pub max_files: Option<usize>,
    pub changed_since: Option<String>,
    pub cooldown_every: Option<usize>,
    pub cooldown_secs: Option<u64>,
}

/// Prepared `ssh` argument array and quoted remote command string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshInvocation {
    pub args: Vec<String>,
    pub remote_command: String,
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || c == '\0')
}

fn validate_no_option_or_whitespace(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.starts_with('-') {
        return Err(format!("{label} must not start with '-' (got '{value}')"));
    }
    if has_control_chars(value) || value.chars().any(char::is_whitespace) {
        return Err(format!(
            "{label} must not contain whitespace or control characters (got '{value}')"
        ));
    }
    Ok(())
}

fn validate_no_traversal_segments(label: &str, value: &str) -> Result<(), String> {
    if value.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "{label} must not contain '..' path traversal segments (got '{value}')"
        ));
    }
    Ok(())
}

fn validate_remote_abs_path(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.starts_with('-') {
        return Err(format!("{label} must not start with '-' (got '{value}')"));
    }
    if has_control_chars(value) {
        return Err(format!("{label} must not contain control characters"));
    }
    if !value.starts_with('/') {
        return Err(format!(
            "{label} must be an absolute POSIX path starting with '/' (got '{value}')"
        ));
    }
    validate_no_traversal_segments(label, value)?;
    Ok(())
}

fn validate_local_path_token(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.starts_with('-') {
        return Err(format!("{label} must not start with '-' (got '{value}')"));
    }
    if has_control_chars(value) {
        return Err(format!("{label} must not contain control characters"));
    }
    Ok(())
}

/// Validate a storage's `[[storages]].remote_scan` configuration (Fail Closed).
pub fn validate_remote_scan_config(storage_id: &str, cfg: &RemoteScanConfig) -> Result<(), String> {
    let prefix = format!("storage '{storage_id}' remote_scan");

    validate_no_option_or_whitespace(&format!("{prefix}.ssh_host"), &cfg.ssh_host)?;
    if cfg.ssh_host.contains('@') {
        return Err(format!(
            "{prefix}.ssh_host must not contain '@' (use ssh_user instead)"
        ));
    }
    if let Some(port) = cfg.ssh_port {
        if port == 0 {
            return Err(format!("{prefix}.ssh_port must be >= 1"));
        }
    }
    if let Some(ref user) = cfg.ssh_user {
        validate_no_option_or_whitespace(&format!("{prefix}.ssh_user"), user)?;
        if user.contains('@') {
            return Err(format!("{prefix}.ssh_user must not contain '@'"));
        }
    }
    if let Some(ref id_file) = cfg.identity_file {
        let s = id_file
            .to_str()
            .ok_or_else(|| format!("{prefix}.identity_file must be valid UTF-8"))?;
        validate_local_path_token(&format!("{prefix}.identity_file"), s)?;
    }
    if let Some(ref kh_file) = cfg.known_hosts_file {
        let s = kh_file
            .to_str()
            .ok_or_else(|| format!("{prefix}.known_hosts_file must be valid UTF-8"))?;
        validate_local_path_token(&format!("{prefix}.known_hosts_file"), s)?;
    }

    if cfg.remote_bin.is_empty() {
        return Err(format!("{prefix}.remote_bin must not be empty"));
    }
    if cfg.remote_bin.starts_with('-') {
        return Err(format!(
            "{prefix}.remote_bin must not start with '-' (got '{}')",
            cfg.remote_bin
        ));
    }
    if has_control_chars(&cfg.remote_bin) {
        return Err(format!(
            "{prefix}.remote_bin must not contain control characters"
        ));
    }
    if cfg.remote_bin.contains('/') {
        validate_remote_abs_path(&format!("{prefix}.remote_bin"), &cfg.remote_bin)?;
    } else if cfg.remote_bin.chars().any(char::is_whitespace) {
        return Err(format!(
            "{prefix}.remote_bin binary name must not contain whitespace"
        ));
    }

    validate_remote_abs_path(&format!("{prefix}.remote_root"), &cfg.remote_root)?;

    if let Some(ref cache) = cfg.remote_state_cache {
        validate_remote_abs_path(&format!("{prefix}.remote_state_cache"), cache)?;
    }
    if let Some(ref spec) = cfg.changed_since {
        parse_changed_since_ns(spec)
            .map_err(|e| format!("{prefix}.changed_since is invalid: {e}"))?;
    }
    if let Some(timeout) = cfg.connect_timeout_secs {
        if !(1..=300).contains(&timeout) {
            return Err(format!(
                "{prefix}.connect_timeout_secs must be between 1 and 300 (got {timeout})"
            ));
        }
    }
    Ok(())
}

/// Safely quote a single token for execution by a remote POSIX shell.
///
/// Rejects NUL bytes and CR/LF characters so control newlines can never split commands.
pub fn posix_shell_quote(arg: &str) -> Result<String, String> {
    if arg.contains('\0') || arg.contains('\n') || arg.contains('\r') {
        return Err("remote command argument must not contain NUL or newline characters".into());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Build a hardened OpenSSH `ssh` invocation for running `wingpv-agent` or `wingpv manifest emit`
/// on a remote NAS and streaming JSONL records over stdout.
pub fn build_ssh_invocation(
    storage: &StorageConfig,
    hash_algo: HashAlgorithm,
    job_id: &str,
    overrides: &RemoteScanOverrides,
) -> Result<SshInvocation, String> {
    let rc = storage
        .remote_scan
        .as_ref()
        .ok_or_else(|| format!("storage '{}' has no [remote_scan] configured", storage.id))?;
    validate_remote_scan_config(&storage.id, rc)?;
    validate_no_option_or_whitespace("storage.id", &storage.id)?;
    validate_no_option_or_whitespace("job_id", job_id)?;

    let effective_changed_since = overrides
        .changed_since
        .as_deref()
        .or(rc.changed_since.as_deref());
    if let Some(spec) = effective_changed_since {
        parse_changed_since_ns(spec)
            .map_err(|e| format!("invalid --changed-since value '{spec}': {e}"))?;
    }

    let cooldown_every = overrides.cooldown_every.unwrap_or(rc.cooldown_every);
    let cooldown_secs = overrides.cooldown_secs.unwrap_or(rc.cooldown_secs);
    let connect_timeout = rc
        .connect_timeout_secs
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);

    let mut remote_tokens: Vec<String> = Vec::new();
    remote_tokens.push(rc.remote_bin.clone());
    match rc.binary_kind {
        RemoteScanBinaryKind::WingpvAgent => {
            remote_tokens.push("--storage".to_string());
            remote_tokens.push(storage.id.clone());
            remote_tokens.push("--hash".to_string());
            remote_tokens.push(hash_algo.as_str().to_string());
            remote_tokens.push("--progress-format".to_string());
            remote_tokens.push("jsonl".to_string());
            remote_tokens.push("--job-id".to_string());
            remote_tokens.push(job_id.to_string());
        }
        RemoteScanBinaryKind::Wingpv => {
            remote_tokens.push("--no-pager".to_string());
            remote_tokens.push("--no-color".to_string());
            remote_tokens.push("manifest".to_string());
            remote_tokens.push("emit".to_string());
            remote_tokens.push("--storage".to_string());
            remote_tokens.push(storage.id.clone());
            remote_tokens.push("--hash".to_string());
            remote_tokens.push(hash_algo.as_str().to_string());
        }
    }

    if rc.native_exif {
        remote_tokens.push("--native-exif".to_string());
    }
    if cooldown_every > 0 && cooldown_secs > 0 {
        remote_tokens.push("--cooldown-every".to_string());
        remote_tokens.push(cooldown_every.to_string());
        remote_tokens.push("--cooldown-secs".to_string());
        remote_tokens.push(cooldown_secs.to_string());
    }
    if let Some(ref cache) = rc.remote_state_cache {
        remote_tokens.push("--state-cache".to_string());
        remote_tokens.push(cache.clone());
        remote_tokens.push("--wait-cache-ack".to_string());
    }
    if let Some(spec) = effective_changed_since {
        remote_tokens.push("--changed-since".to_string());
        remote_tokens.push(spec.to_string());
    }
    if let Some(max_files) = overrides.max_files {
        remote_tokens.push("--max-files".to_string());
        remote_tokens.push(max_files.to_string());
    }
    for ex in &storage.exclude_paths {
        let s = ex
            .to_str()
            .ok_or_else(|| "storage exclude_paths entry must be valid UTF-8".to_string())?;
        validate_local_path_token("storage.exclude_paths", s)?;
        validate_no_traversal_segments("storage.exclude_paths", s)?;
        remote_tokens.push("--exclude".to_string());
        remote_tokens.push(s.to_string());
    }
    remote_tokens.push("--".to_string());
    remote_tokens.push(rc.remote_root.clone());

    let quoted_tokens: Result<Vec<String>, String> = remote_tokens
        .iter()
        .map(|tok| posix_shell_quote(tok))
        .collect();
    let remote_command = quoted_tokens?.join(" ");

    let mut args = Vec::new();
    // Omit `-n` when waiting for a receiver-confirmed state-cache ACK over piped stdin.
    if rc.remote_state_cache.is_none() {
        args.push("-n".to_string());
    }
    args.extend([
        "-T".to_string(),
        "-x".to_string(),
        "-a".to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={connect_timeout}"),
        "-o".to_string(),
        "ServerAliveInterval=15".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-o".to_string(),
        "ClearAllForwardings=yes".to_string(),
    ]);

    if let Some(ref id_file) = rc.identity_file {
        let s = id_file
            .to_str()
            .ok_or_else(|| "identity_file must be valid UTF-8".to_string())?;
        args.push("-o".to_string());
        args.push("IdentitiesOnly=yes".to_string());
        args.push("-i".to_string());
        args.push(s.to_string());
    }
    if let Some(ref kh_file) = rc.known_hosts_file {
        let s = kh_file
            .to_str()
            .ok_or_else(|| "known_hosts_file must be valid UTF-8".to_string())?;
        args.push("-o".to_string());
        args.push(format!("UserKnownHostsFile={s}"));
    }
    if let Some(port) = rc.ssh_port {
        args.push("-p".to_string());
        args.push(port.to_string());
    }

    let destination = match rc.ssh_user.as_deref() {
        Some(user) => format!("{user}@{}", rc.ssh_host),
        None => rc.ssh_host.clone(),
    };
    args.push("--".to_string());
    args.push(destination);
    args.push(remote_command.clone());

    Ok(SshInvocation {
        args,
        remote_command,
    })
}

#[cfg(test)]
mod tests;
