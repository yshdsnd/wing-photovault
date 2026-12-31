//! Least-privilege per-user OS logon autostart management for `wingpv daemon run`.
//!
//! - Uses `#![forbid(unsafe_code)]` (inherited from crate root), argument arrays only (no shell
//!   concatenation), and no Administrator / root privileges.
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` via `reg.exe` (all stdout/stderr
//!   captured via `.output()` so JSON/JSONL output stays clean; key-level query distinguishes
//!   missing values from query failures).
//! - macOS: `~/Library/LaunchAgents/io.wingphotovault.<entry_id>.plist`.
//! - Linux / FreeBSD / other Unix: `${XDG_CONFIG_HOME:-~/.config}/autostart/<entry_id>.desktop`
//!   with 2-stage Desktop Entry `Exec=` escaping (exec arg quoting followed by string escaping).
//! - File-based artifacts reject symlinks / non-regular files and replace atomically via an
//!   exclusively created temp file + `sync_all` + `rename`.
//! - `status` and `uninstall` do not require `Config::load` or an existing config file, and accept
//!   `--entry-id` so stale entries can always be inspected or removed.
//! - `--dry-run` performs zero writes to the registry or filesystem.

#[cfg(test)]
mod tests;

use std::fs;
#[cfg(any(unix, test))]
use std::fs::OpenOptions;
#[cfg(any(unix, test))]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
#[cfg(any(unix, test))]
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use wing_photovault_core::config::Config;

use crate::cli::{DaemonAutostartAction, DaemonAutostartArgs, OutputFormat};
use crate::common::print_json;

#[cfg(any(unix, test))]
static TMP_FILE_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AutostartReport {
    pub(crate) action: String,
    pub(crate) platform: String,
    pub(crate) dry_run: bool,
    pub(crate) entry_id: String,
    pub(crate) location: String,
    pub(crate) command: String,
    pub(crate) installed: bool,
    pub(crate) matches_expected: bool,
    pub(crate) changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallSpec {
    entry_id: String,
    exe_path: String,
    config_path: String,
    resume_interrupted: bool,
}

impl InstallSpec {
    fn from_paths(exe_path: &Path, config_path: &Path, resume_interrupted: bool) -> Result<Self> {
        let exe = exe_path
            .to_str()
            .context("wingpv executable path must be valid UTF-8 for autostart registration")?;
        let cfg = config_path
            .to_str()
            .context("config path must be valid UTF-8 for autostart registration")?;
        validate_autostart_path("executable", exe)?;
        validate_autostart_path("config", cfg)?;
        Ok(Self {
            entry_id: entry_id_for_config(cfg),
            exe_path: exe.to_string(),
            config_path: cfg.to_string(),
            resume_interrupted,
        })
    }

    #[cfg(unix)]
    fn argv(&self) -> Vec<String> {
        let mut args = vec![
            self.exe_path.clone(),
            "--config".to_string(),
            self.config_path.clone(),
            "daemon".to_string(),
            "run".to_string(),
        ];
        if self.resume_interrupted {
            args.push("--resume-interrupted".to_string());
        }
        args
    }
}

enum ResolvedAutostartOp {
    Status {
        entry_id: String,
        expected: Option<InstallSpec>,
    },
    Install {
        spec: InstallSpec,
        dry_run: bool,
    },
    Uninstall {
        entry_id: String,
        expected: Option<InstallSpec>,
        dry_run: bool,
    },
}

fn validate_autostart_path(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("{label} path must not be empty");
    }
    if value.contains('\0') || value.contains('\r') || value.contains('\n') {
        bail!("{label} path contains forbidden control characters");
    }
    if cfg!(windows) && value.contains('"') {
        bail!("{label} path contains forbidden double quote character");
    }
    Ok(())
}

pub(crate) fn validate_entry_id(raw: &str) -> Result<String> {
    let id = raw.trim();
    let Some(suffix) = id.strip_prefix("wingpv-daemon-") else {
        bail!("entry_id '{id}' must start with 'wingpv-daemon-'");
    };
    if suffix.is_empty() || id.len() > 64 {
        bail!("entry_id '{id}' has invalid length");
    }
    if !suffix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("entry_id '{id}' contains invalid characters");
    }
    Ok(id.to_string())
}

pub(crate) fn entry_id_for_config(canonical_config: &str) -> String {
    let hash = blake3::hash(canonical_config.as_bytes()).to_hex();
    format!("wingpv-daemon-{}", &hash[..12])
}

#[cfg(any(windows, test))]
pub(crate) fn format_windows_run_command(
    exe_path: &str,
    config_path: &str,
    resume_interrupted: bool,
) -> String {
    let mut cmd = format!("\"{exe_path}\" --config \"{config_path}\" daemon run");
    if resume_interrupted {
        cmd.push_str(" --resume-interrupted");
    }
    cmd
}

#[cfg(any(windows, test))]
pub(crate) fn parse_reg_query_value(stdout: &str, entry_id: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(entry_id) else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        for reg_type in ["REG_SZ", "REG_EXPAND_SZ"] {
            if let Some(val) = rest.strip_prefix(reg_type) {
                return Some(val.trim_start().to_string());
            }
        }
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn render_macos_plist(entry_id: &str, argv: &[String]) -> String {
    let label = format!("io.wingphotovault.{entry_id}");
    let mut args_xml = String::new();
    for arg in argv {
        args_xml.push_str("    <string>");
        args_xml.push_str(&xml_escape(arg));
        args_xml.push_str("</string>\n");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{}</string>\n  <key>ProgramArguments</key>\n  <array>\n{}  </array>\n  <key>RunAtLoad</key>\n  <true/>\n  <key>KeepAlive</key>\n  <false/>\n</dict>\n</plist>\n",
        xml_escape(&label),
        args_xml
    )
}

/// Stage 1 of XDG Desktop Entry `Exec=` escaping: quote one argument according to the Exec key
/// specification (`\`, `"`, `` ` ``, `$` backslash-escaped, `%` doubled to `%%`).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn desktop_exec_quote_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' | '"' | '`' | '$' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Stage 2 of XDG Desktop Entry `Exec=` escaping: escape the string value itself (`\` -> `\\`,
/// control chars escaped). A literal backslash inside an argument therefore becomes `\\\\` in
/// the `.desktop` file so Desktop Entry parsers recover the exact original argv.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn desktop_string_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(crate) fn render_xdg_desktop(entry_id: &str, argv: &[String]) -> String {
    let exec_raw = argv
        .iter()
        .map(|a| desktop_exec_quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let exec_line = desktop_string_escape(&exec_raw);
    format!(
        "[Desktop Entry]\nType=Application\nName=WING PhotoVault Daemon ({entry_id})\nComment=Start WING PhotoVault resident job manager at user logon\nExec={exec_line}\nTerminal=false\nHidden=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(any(unix, test))]
fn ensure_parent_not_symlink(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    bail!(
                        "refusing to use non-directory or symlinked autostart parent '{}'",
                        parent.display()
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to inspect autostart parent directory '{}'",
                        parent.display()
                    )
                });
            }
        }
    }
    Ok(())
}

/// Inspect `path` without following symlinks. Returns `Ok(true)` for an existing regular file,
/// `Ok(false)` when absent, and `Err` for symlinks, directories, FIFOs, sockets, or devices.
#[cfg(any(unix, test))]
fn ensure_not_symlink_or_special(path: &Path) -> Result<bool> {
    ensure_parent_not_symlink(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                bail!(
                    "refusing to access symlink or non-regular autostart file '{}'",
                    path.display()
                );
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err)
            .with_context(|| format!("failed to inspect autostart file '{}'", path.display())),
    }
}

#[cfg(any(unix, test))]
fn write_file_atomically(path: &Path, entry_id: &str, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create autostart directory '{}'",
            parent.display()
        )
    })?;
    ensure_parent_not_symlink(path)?;

    let pid = std::process::id();
    let nonce = TMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{entry_id}.tmp-{pid}-{nonce}"));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .with_context(|| format!("failed to create temp autostart file '{}'", tmp_path.display()))?;

    let write_res = (|| -> Result<()> {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("failed to write temp autostart file '{}'", tmp_path.display()));
    }

    // Re-check destination immediately before atomic replacement.
    if let Err(err) = ensure_not_symlink_or_special(path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to atomically replace autostart file '{}'",
                path.display()
            )
        });
    }
    Ok(())
}

#[cfg(any(unix, test))]
fn status_file_artifact(
    platform: &str,
    entry_id: &str,
    path: &Path,
    expected_content: Option<&str>,
    fallback_command: &str,
) -> Result<AutostartReport> {
    let exists = ensure_not_symlink_or_special(path)?;
    let (installed, matches_expected) = if exists {
        let existing = fs::read_to_string(path)
            .with_context(|| format!("failed to read autostart file '{}'", path.display()))?;
        let matches = expected_content.is_some_and(|exp| existing == exp);
        (true, matches)
    } else {
        (false, false)
    };
    Ok(AutostartReport {
        action: "status".to_string(),
        platform: platform.to_string(),
        dry_run: false,
        entry_id: entry_id.to_string(),
        location: path.display().to_string(),
        command: fallback_command.to_string(),
        installed,
        matches_expected,
        changed: false,
    })
}

#[cfg(any(unix, test))]
fn install_file_artifact(
    platform: &str,
    entry_id: &str,
    path: &Path,
    expected_content: &str,
    command: &str,
    dry_run: bool,
) -> Result<AutostartReport> {
    let exists = ensure_not_symlink_or_special(path)?;
    let (installed, matches_expected) = if exists {
        let existing = fs::read_to_string(path)
            .with_context(|| format!("failed to read autostart file '{}'", path.display()))?;
        (true, existing == expected_content)
    } else {
        (false, false)
    };
    let would_change = !installed || !matches_expected;
    if !dry_run && would_change {
        write_file_atomically(path, entry_id, expected_content)?;
    }
    Ok(AutostartReport {
        action: "install".to_string(),
        platform: platform.to_string(),
        dry_run,
        entry_id: entry_id.to_string(),
        location: path.display().to_string(),
        command: command.to_string(),
        installed: if dry_run { installed } else { true },
        matches_expected: if dry_run { matches_expected } else { true },
        changed: !dry_run && would_change,
    })
}

#[cfg(any(unix, test))]
fn uninstall_file_artifact(
    platform: &str,
    entry_id: &str,
    path: &Path,
    command: &str,
    dry_run: bool,
) -> Result<AutostartReport> {
    let existed = ensure_not_symlink_or_special(path)?;
    if !dry_run && existed {
        fs::remove_file(path)
            .with_context(|| format!("failed to remove autostart file '{}'", path.display()))?;
    }
    Ok(AutostartReport {
        action: "uninstall".to_string(),
        platform: platform.to_string(),
        dry_run,
        entry_id: entry_id.to_string(),
        location: path.display().to_string(),
        command: command.to_string(),
        installed: if dry_run { existed } else { false },
        matches_expected: false,
        changed: !dry_run && existed,
    })
}

#[cfg(any(windows, test))]
pub(crate) fn reg_query_lists_subkey(stdout: &str, full_subkey: &str) -> bool {
    stdout
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case(full_subkey))
}

#[cfg(windows)]
const WIN_CURRENT_VERSION_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion";
#[cfg(windows)]
const WIN_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const WIN_RUN_KEY_FULL: &str = r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn format_reg_failure(op: &str, out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit={}", out.status)
    };
    format!("`{op}` failed ({}): {detail}", out.status)
}

/// Query the entire `HKCU\...\Run` key so a missing value returns `Ok(None)` unambiguously,
/// while access-denied / I/O / registry errors return `Err(...)` Fail Closed. On fresh Windows
/// profiles where the `Run` key itself does not exist yet, confirm its absence via the parent
/// `CurrentVersion` key without relying on localized `reg.exe` error messages.
#[cfg(windows)]
fn query_windows_run_value(entry_id: &str) -> Result<Option<String>> {
    let out = Command::new("reg")
        .args(["query", WIN_RUN_KEY])
        .output()
        .context("failed to execute `reg query`")?;
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Ok(parse_reg_query_value(&stdout, entry_id));
    }
    if let Ok(parent_out) = Command::new("reg")
        .args(["query", WIN_CURRENT_VERSION_KEY])
        .output()
    {
        if parent_out.status.success() {
            let parent_stdout = String::from_utf8_lossy(&parent_out.stdout);
            if !reg_query_lists_subkey(&parent_stdout, WIN_RUN_KEY_FULL) {
                return Ok(None);
            }
        }
    }
    bail!("{}", format_reg_failure("reg query", &out));
}

#[cfg(windows)]
fn run_platform_autostart(op: &ResolvedAutostartOp) -> Result<AutostartReport> {
    match op {
        ResolvedAutostartOp::Status { entry_id, expected } => {
            let expected_cmd = expected
                .as_ref()
                .map(|s| format_windows_run_command(&s.exe_path, &s.config_path, s.resume_interrupted));
            let location = format!("{WIN_RUN_KEY}\\{entry_id}");
            let existing = query_windows_run_value(entry_id)?;
            let installed = existing.is_some();
            let matches_expected = match (&existing, &expected_cmd) {
                (Some(cur), Some(exp)) => cur == exp,
                _ => false,
            };
            let command = existing.or(expected_cmd).unwrap_or_default();
            Ok(AutostartReport {
                action: "status".to_string(),
                platform: "windows".to_string(),
                dry_run: false,
                entry_id: entry_id.clone(),
                location,
                command,
                installed,
                matches_expected,
                changed: false,
            })
        }
        ResolvedAutostartOp::Install { spec, dry_run } => {
            let command =
                format_windows_run_command(&spec.exe_path, &spec.config_path, spec.resume_interrupted);
            let location = format!("{WIN_RUN_KEY}\\{}", spec.entry_id);
            let existing = query_windows_run_value(&spec.entry_id)?;
            let installed = existing.is_some();
            let matches_expected = existing.as_deref() == Some(command.as_str());
            let would_change = !installed || !matches_expected;
            if !dry_run && would_change {
                let out = Command::new("reg")
                    .args([
                        "add",
                        WIN_RUN_KEY,
                        "/v",
                        &spec.entry_id,
                        "/t",
                        "REG_SZ",
                        "/d",
                        &command,
                        "/f",
                    ])
                    .output()
                    .context("failed to execute `reg add`")?;
                if !out.status.success() {
                    bail!("{}", format_reg_failure("reg add", &out));
                }
            }
            Ok(AutostartReport {
                action: "install".to_string(),
                platform: "windows".to_string(),
                dry_run: *dry_run,
                entry_id: spec.entry_id.clone(),
                location,
                command,
                installed: if *dry_run { installed } else { true },
                matches_expected: if *dry_run { matches_expected } else { true },
                changed: !*dry_run && would_change,
            })
        }
        ResolvedAutostartOp::Uninstall {
            entry_id,
            expected,
            dry_run,
        } => {
            let expected_cmd = expected
                .as_ref()
                .map(|s| format_windows_run_command(&s.exe_path, &s.config_path, s.resume_interrupted));
            let location = format!("{WIN_RUN_KEY}\\{entry_id}");
            let existing = query_windows_run_value(entry_id)?;
            let installed = existing.is_some();
            if !dry_run && installed {
                let out = Command::new("reg")
                    .args(["delete", WIN_RUN_KEY, "/v", entry_id, "/f"])
                    .output()
                    .context("failed to execute `reg delete`")?;
                if !out.status.success() {
                    bail!("{}", format_reg_failure("reg delete", &out));
                }
            }
            let command = existing.or(expected_cmd).unwrap_or_default();
            Ok(AutostartReport {
                action: "uninstall".to_string(),
                platform: "windows".to_string(),
                dry_run: *dry_run,
                entry_id: entry_id.clone(),
                location,
                command,
                installed: if *dry_run { installed } else { false },
                matches_expected: false,
                changed: !*dry_run && installed,
            })
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_plist_path(entry_id: &str) -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("LaunchAgents")
        .join(format!("io.wingphotovault.{entry_id}.plist")))
}

#[cfg(target_os = "macos")]
fn run_platform_autostart(op: &ResolvedAutostartOp) -> Result<AutostartReport> {
    match op {
        ResolvedAutostartOp::Status { entry_id, expected } => {
            let path = macos_plist_path(entry_id)?;
            let (expected_content, command) = match expected {
                Some(spec) => {
                    let argv = spec.argv();
                    (Some(render_macos_plist(entry_id, &argv)), argv.join(" "))
                }
                None => (None, String::new()),
            };
            status_file_artifact("macos", entry_id, &path, expected_content.as_deref(), &command)
        }
        ResolvedAutostartOp::Install { spec, dry_run } => {
            let argv = spec.argv();
            let command = argv.join(" ");
            let path = macos_plist_path(&spec.entry_id)?;
            let content = render_macos_plist(&spec.entry_id, &argv);
            install_file_artifact("macos", &spec.entry_id, &path, &content, &command, *dry_run)
        }
        ResolvedAutostartOp::Uninstall {
            entry_id,
            expected,
            dry_run,
        } => {
            let path = macos_plist_path(entry_id)?;
            let command = expected
                .as_ref()
                .map(|s| s.argv().join(" "))
                .unwrap_or_default();
            uninstall_file_artifact("macos", entry_id, &path, &command, *dry_run)
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_desktop_path(entry_id: &str) -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME").context("HOME environment variable is not set")?;
            PathBuf::from(home).join(".config")
        }
    };
    Ok(base.join("autostart").join(format!("{entry_id}.desktop")))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run_platform_autostart(op: &ResolvedAutostartOp) -> Result<AutostartReport> {
    match op {
        ResolvedAutostartOp::Status { entry_id, expected } => {
            let path = xdg_desktop_path(entry_id)?;
            let (expected_content, command) = match expected {
                Some(spec) => {
                    let argv = spec.argv();
                    (Some(render_xdg_desktop(entry_id, &argv)), argv.join(" "))
                }
                None => (None, String::new()),
            };
            status_file_artifact("unix", entry_id, &path, expected_content.as_deref(), &command)
        }
        ResolvedAutostartOp::Install { spec, dry_run } => {
            let argv = spec.argv();
            let command = argv.join(" ");
            let path = xdg_desktop_path(&spec.entry_id)?;
            let content = render_xdg_desktop(&spec.entry_id, &argv);
            install_file_artifact("unix", &spec.entry_id, &path, &content, &command, *dry_run)
        }
        ResolvedAutostartOp::Uninstall {
            entry_id,
            expected,
            dry_run,
        } => {
            let path = xdg_desktop_path(entry_id)?;
            let command = expected
                .as_ref()
                .map(|s| s.argv().join(" "))
                .unwrap_or_default();
            uninstall_file_artifact("unix", entry_id, &path, &command, *dry_run)
        }
    }
}

fn normalize_config_path_without_requiring_exists(config_path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(config_path) {
        return canon;
    }
    if let (Some(parent), Some(file_name)) = (config_path.parent(), config_path.file_name()) {
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                return canon_parent.join(file_name);
            }
        }
    }
    config_path.to_path_buf()
}

pub(crate) fn run_daemon_autostart(
    config_path: &Path,
    args: &DaemonAutostartArgs,
    format: OutputFormat,
) -> Result<()> {
    let op = match &args.action {
        DaemonAutostartAction::Install {
            dry_run,
            no_resume_interrupted,
        } => {
            let _ = Config::load(config_path)
                .with_context(|| format!("failed to load config: {}", config_path.display()))?;
            let canonical_cfg = fs::canonicalize(config_path).with_context(|| {
                format!(
                    "config file must exist for autostart registration: {}",
                    config_path.display()
                )
            })?;
            let exe_path =
                std::env::current_exe().context("failed to resolve current wingpv path")?;
            let spec = InstallSpec::from_paths(&exe_path, &canonical_cfg, !*no_resume_interrupted)?;
            ResolvedAutostartOp::Install {
                spec,
                dry_run: *dry_run,
            }
        }
        DaemonAutostartAction::Status { entry_id } => match entry_id.as_deref() {
            Some(raw) => ResolvedAutostartOp::Status {
                entry_id: validate_entry_id(raw)?,
                expected: None,
            },
            None => {
                let norm_cfg = normalize_config_path_without_requiring_exists(config_path);
                let cfg_str = norm_cfg.to_string_lossy().into_owned();
                let derived_id = entry_id_for_config(&cfg_str);
                let expected = std::env::current_exe()
                    .ok()
                    .and_then(|exe| InstallSpec::from_paths(&exe, &norm_cfg, true).ok());
                ResolvedAutostartOp::Status {
                    entry_id: derived_id,
                    expected,
                }
            }
        },
        DaemonAutostartAction::Uninstall { dry_run, entry_id } => match entry_id.as_deref() {
            Some(raw) => ResolvedAutostartOp::Uninstall {
                entry_id: validate_entry_id(raw)?,
                expected: None,
                dry_run: *dry_run,
            },
            None => {
                let norm_cfg = normalize_config_path_without_requiring_exists(config_path);
                let cfg_str = norm_cfg.to_string_lossy().into_owned();
                let derived_id = entry_id_for_config(&cfg_str);
                let expected = std::env::current_exe()
                    .ok()
                    .and_then(|exe| InstallSpec::from_paths(&exe, &norm_cfg, true).ok());
                ResolvedAutostartOp::Uninstall {
                    entry_id: derived_id,
                    expected,
                    dry_run: *dry_run,
                }
            }
        },
    };
    let report = run_platform_autostart(&op)?;
    emit_autostart_report(&report, format)
}

fn emit_autostart_report(report: &AutostartReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => print_json(report),
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(report)?);
            Ok(())
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}autostart {} ({}) entry_id={} installed={} matches={} changed={}",
                report.action,
                report.platform,
                report.entry_id,
                report.installed,
                report.matches_expected,
                report.changed
            );
            println!("  location: {}", report.location);
            println!("  command:  {}", report.command);
            Ok(())
        }
    }
}
