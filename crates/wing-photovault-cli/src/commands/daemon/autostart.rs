//! Least-privilege per-user OS logon autostart management for `wingpv daemon run`.
//!
//! - Uses `#![forbid(unsafe_code)]` (inherited from crate root), argument arrays only (no shell
//!   concatenation), and no Administrator / root privileges.
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` via `reg.exe`.
//! - macOS: `~/Library/LaunchAgents/io.wingphotovault.<entry_id>.plist`.
//! - Linux / FreeBSD / other Unix: `${XDG_CONFIG_HOME:-~/.config}/autostart/<entry_id>.desktop`.
//! - `--dry-run` performs zero writes to the registry or filesystem.

#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::cli::{DaemonAutostartAction, DaemonAutostartArgs, OutputFormat};
use crate::common::print_json;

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
struct AutostartSpec {
    entry_id: String,
    exe_path: String,
    config_path: String,
    resume_interrupted: bool,
}

impl AutostartSpec {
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

pub(crate) fn entry_id_for_config(canonical_config: &str) -> String {
    let hash = blake3::hash(canonical_config.as_bytes()).to_hex();
    format!("wingpv-daemon-{}", &hash[..12])
}

#[cfg(any(windows, test))]
pub(crate) fn format_windows_run_command(exe_path: &str, config_path: &str, resume_interrupted: bool) -> String {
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

#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn desktop_exec_quote(arg: &str) -> String {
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

#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(crate) fn render_xdg_desktop(entry_id: &str, argv: &[String]) -> String {
    let exec_line = argv
        .iter()
        .map(|a| desktop_exec_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Desktop Entry]\nType=Application\nName=WING PhotoVault Daemon ({entry_id})\nComment=Start WING PhotoVault resident job manager at user logon\nExec={exec_line}\nTerminal=false\nHidden=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(any(unix, test))]
fn status_file_artifact(
    platform: &str,
    entry_id: &str,
    path: &Path,
    expected_content: &str,
    command: &str,
) -> Result<AutostartReport> {
    let (installed, matches_expected) = match fs::read_to_string(path) {
        Ok(existing) => (true, existing == expected_content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read autostart file '{}'", path.display()));
        }
    };
    Ok(AutostartReport {
        action: "status".to_string(),
        platform: platform.to_string(),
        dry_run: false,
        entry_id: entry_id.to_string(),
        location: path.display().to_string(),
        command: command.to_string(),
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
    let (installed, matches_expected) = match fs::read_to_string(path) {
        Ok(existing) => (true, existing == expected_content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read autostart file '{}'", path.display()));
        }
    };
    let would_change = !installed || !matches_expected;
    if !dry_run && would_change {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create autostart directory '{}'",
                    parent.display()
                )
            })?;
        }
        fs::write(path, expected_content).with_context(|| {
            format!("failed to write autostart file '{}'", path.display())
        })?;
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
    let existed = path.exists();
    if !dry_run && existed {
        fs::remove_file(path).with_context(|| {
            format!("failed to remove autostart file '{}'", path.display())
        })?;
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

#[cfg(windows)]
const WIN_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn query_windows_run_value(entry_id: &str) -> Result<Option<String>> {
    let out = Command::new("reg")
        .args(["query", WIN_RUN_KEY, "/v", entry_id])
        .output()
        .context("failed to execute `reg query`")?;
    if !out.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_reg_query_value(&stdout, entry_id))
}

#[cfg(windows)]
fn run_platform_autostart(spec: &AutostartSpec, action: &DaemonAutostartAction) -> Result<AutostartReport> {
    let command = format_windows_run_command(&spec.exe_path, &spec.config_path, spec.resume_interrupted);
    let location = format!("{WIN_RUN_KEY}\\{}", spec.entry_id);
    let existing = query_windows_run_value(&spec.entry_id)?;
    let installed = existing.is_some();
    let matches_expected = existing.as_deref() == Some(command.as_str());

    match action {
        DaemonAutostartAction::Status => Ok(AutostartReport {
            action: "status".to_string(),
            platform: "windows".to_string(),
            dry_run: false,
            entry_id: spec.entry_id.clone(),
            location,
            command,
            installed,
            matches_expected,
            changed: false,
        }),
        DaemonAutostartAction::Install { dry_run, .. } => {
            let would_change = !installed || !matches_expected;
            if !dry_run && would_change {
                let status = Command::new("reg")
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
                    .status()
                    .context("failed to execute `reg add`")?;
                if !status.success() {
                    bail!("`reg add` exited with status {status}");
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
        DaemonAutostartAction::Uninstall { dry_run } => {
            if !dry_run && installed {
                let status = Command::new("reg")
                    .args(["delete", WIN_RUN_KEY, "/v", &spec.entry_id, "/f"])
                    .status()
                    .context("failed to execute `reg delete`")?;
                if !status.success() {
                    bail!("`reg delete` exited with status {status}");
                }
            }
            Ok(AutostartReport {
                action: "uninstall".to_string(),
                platform: "windows".to_string(),
                dry_run: *dry_run,
                entry_id: spec.entry_id.clone(),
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
fn run_platform_autostart(spec: &AutostartSpec, action: &DaemonAutostartAction) -> Result<AutostartReport> {
    let argv = spec.argv();
    let command = argv.join(" ");
    let path = macos_plist_path(&spec.entry_id)?;
    let content = render_macos_plist(&spec.entry_id, &argv);
    match action {
        DaemonAutostartAction::Status => {
            status_file_artifact("macos", &spec.entry_id, &path, &content, &command)
        }
        DaemonAutostartAction::Install { dry_run, .. } => {
            install_file_artifact("macos", &spec.entry_id, &path, &content, &command, *dry_run)
        }
        DaemonAutostartAction::Uninstall { dry_run } => {
            uninstall_file_artifact("macos", &spec.entry_id, &path, &command, *dry_run)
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
fn run_platform_autostart(spec: &AutostartSpec, action: &DaemonAutostartAction) -> Result<AutostartReport> {
    let argv = spec.argv();
    let command = argv.join(" ");
    let path = xdg_desktop_path(&spec.entry_id)?;
    let content = render_xdg_desktop(&spec.entry_id, &argv);
    match action {
        DaemonAutostartAction::Status => {
            status_file_artifact("unix", &spec.entry_id, &path, &content, &command)
        }
        DaemonAutostartAction::Install { dry_run, .. } => {
            install_file_artifact("unix", &spec.entry_id, &path, &content, &command, *dry_run)
        }
        DaemonAutostartAction::Uninstall { dry_run } => {
            uninstall_file_artifact("unix", &spec.entry_id, &path, &command, *dry_run)
        }
    }
}

fn resolve_canonical_config(config_path: &Path) -> Result<PathBuf> {
    fs::canonicalize(config_path).with_context(|| {
        format!(
            "config file must exist for autostart registration: {}",
            config_path.display()
        )
    })
}

pub(crate) fn run_daemon_autostart(
    config_path: &Path,
    args: &DaemonAutostartArgs,
    format: OutputFormat,
) -> Result<()> {
    let canonical_cfg = resolve_canonical_config(config_path)?;
    let exe_path = std::env::current_exe().context("failed to resolve current wingpv path")?;
    let resume_interrupted = match &args.action {
        DaemonAutostartAction::Install {
            no_resume_interrupted,
            ..
        } => !*no_resume_interrupted,
        DaemonAutostartAction::Status | DaemonAutostartAction::Uninstall { .. } => true,
    };
    let spec = AutostartSpec::from_paths(&exe_path, &canonical_cfg, resume_interrupted)?;
    let report = run_platform_autostart(&spec, &args.action)?;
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
