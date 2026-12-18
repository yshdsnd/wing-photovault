//! OS-specific drive / mount-point discovery helpers for the interactive setup wizard.
//! Strictly safe Rust (`#![forbid(unsafe_code)]`) with graceful fallback on all platforms.

use std::path::{Path, PathBuf};

/// Reserved metadata mirror directory placed under a separate-failure-domain managed storage root
/// for DB + config disaster-recovery snapshots. Automatically skipped by the file scanner.
pub const META_BACKUP_DIR_NAME: &str = ".wing-photovault-meta";

/// Reserved hidden trash directory placed directly under each managed storage root for O(1)
/// same-volume reversible soft-deletes (`wingpv trash`). Automatically skipped by the file scanner.
pub const TRASH_DIR_NAME: &str = ".wing-photovault-trash";

/// Reserved hidden quarantine fallback directory placed directly under each managed storage root
/// when no dedicated `tier = "quarantine"` storage is configured. Automatically skipped by the scanner.
pub const QUARANTINE_DIR_NAME: &str = ".wing-photovault-quarantine";

/// Standard OS-appropriate production directories for WING PhotoVault (no admin privileges required).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub bin_dir: PathBuf,
    pub config_dir: PathBuf,
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub backup_dir: PathBuf,
}

/// Return the standard production layout for the current user:
/// - Windows: `%LOCALAPPDATA%\WING-PhotoVault\{bin,config,data,backups}`
/// - Unix/macOS: `~/.local/bin`, `~/.config/wing-photovault`, `~/.local/share/wing-photovault`
pub fn default_app_paths() -> Option<AppPaths> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|u| PathBuf::from(u).join("AppData").join("Local"))
            })?;
        let root = base.join("WING-PhotoVault");
        let bin_dir = root.join("bin");
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let backup_dir = root.join("backups");
        Some(AppPaths {
            config_path: config_dir.join("wing-photovault.toml"),
            db_path: data_dir.join("wing-photovault.db"),
            bin_dir,
            config_dir,
            data_dir,
            backup_dir,
        })
    }

    #[cfg(not(windows))]
    {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let bin_dir = home.join(".local").join("bin");
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("wing-photovault");
        let data_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("wing-photovault");
        let backup_dir = data_dir.join("backups");
        Some(AppPaths {
            config_path: config_dir.join("wing-photovault.toml"),
            db_path: data_dir.join("wing-photovault.db"),
            bin_dir,
            config_dir,
            data_dir,
            backup_dir,
        })
    }
}

/// Resolve the effective configuration file path using the standard precedence order:
/// 1. Explicit `--config <PATH>` CLI argument
/// 2. `WINGPV_CONFIG` environment variable (when non-empty)
/// 3. `./wing-photovault.toml` in the current working directory (when present; ideal for dev repos)
/// 4. Standard OS production config path (`default_app_paths().config_path`, when present)
/// 5. Fallback `./wing-photovault.toml`
pub fn resolve_default_config_path(cli_override: Option<&Path>) -> PathBuf {
    resolve_config_path_with(
        cli_override,
        std::env::var_os("WINGPV_CONFIG").as_deref(),
        Path::new("wing-photovault.toml"),
        default_app_paths().map(|p| p.config_path).as_deref(),
    )
}

pub(crate) fn resolve_config_path_with(
    cli_override: Option<&Path>,
    env_override: Option<&std::ffi::OsStr>,
    cwd_candidate: &Path,
    prod_candidate: Option<&Path>,
) -> PathBuf {
    if let Some(p) = cli_override {
        return p.to_path_buf();
    }
    if let Some(env_val) = env_override {
        let s = env_val.to_string_lossy();
        if !s.trim().is_empty() {
            return PathBuf::from(s.trim());
        }
    }
    if cwd_candidate.is_file() {
        return cwd_candidate.to_path_buf();
    }
    if let Some(prod) = prod_candidate {
        if prod.is_file() {
            return prod.to_path_buf();
        }
    }
    cwd_candidate.to_path_buf()
}

/// A candidate drive or mount point discovered on the local host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDrive {
    pub path: PathBuf,
    pub label: String,
    pub is_network: bool,
}

/// Returns `true` when `path` looks like a UNC / SMB network path (`\\host\share` or `//host/share`).
pub fn looks_like_network_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    raw.starts_with(r"\\") || raw.starts_with("//")
}

/// Extract a sanitized lowercase identifier stem from a path (for suggesting storage IDs / failure domains).
pub fn suggest_path_token(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\").or_else(|| raw.strip_prefix("//")) {
        let host = rest
            .split(['\\', '/'])
            .next()
            .unwrap_or("nas")
            .split('.')
            .next()
            .unwrap_or("nas");
        let clean = sanitize_id_token(host);
        if !clean.is_empty() {
            return clean;
        }
    }
    // Windows drive letter (e.g. `J:\Users\...` -> `j`)
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return (bytes[0] as char).to_ascii_lowercase().to_string();
    }
    // Unix mount / folder basename
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        let clean = sanitize_id_token(name);
        if !clean.is_empty() {
            return clean;
        }
    }
    "drive".to_string()
}

pub fn sanitize_id_token(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_underscore = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Discover candidate local drives / mount points without requiring elevated privileges or `unsafe` FFI.
pub fn detect_candidate_drives() -> Vec<DetectedDrive> {
    let mut out = Vec::new();

    #[cfg(windows)]
    {
        for letter in b'C'..=b'Z' {
            let root_str = format!("{}:\\", letter as char);
            let root = PathBuf::from(&root_str);
            if root.is_dir() {
                let mut hint = root_str.clone();
                if let Ok(user) = std::env::var("USERNAME") {
                    let pic = root.join("Users").join(&user).join("Pictures");
                    if pic.is_dir() {
                        hint = format!("{root_str} (Pictures フォルダあり: {})", pic.display());
                    }
                }
                out.push(DetectedDrive {
                    path: root,
                    label: hint,
                    is_network: false,
                });
            }
        }
    }

    #[cfg(not(windows))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let pic = PathBuf::from(&home).join("Pictures");
            if pic.is_dir() {
                out.push(DetectedDrive {
                    label: format!("{} (ホーム Pictures)", pic.display()),
                    path: pic,
                    is_network: false,
                });
            }
        }
        for base in ["/Volumes", "/mnt", "/media"] {
            let base_path = Path::new(base);
            if let Ok(entries) = std::fs::read_dir(base_path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        out.push(DetectedDrive {
                            label: p.display().to_string(),
                            path: p,
                            is_network: false,
                        });
                    }
                }
            }
        }
        for nas_vol in ["/volume1", "/volume2", "/volume3", "/volume4"] {
            let p = PathBuf::from(nas_vol);
            if p.is_dir() {
                out.push(DetectedDrive {
                    label: format!("{nas_vol} (NAS ボリューム)"),
                    path: p,
                    is_network: false,
                });
            }
        }
    }

    out
}

/// Query available free disk space (in bytes) for the filesystem containing `path`,
/// using strictly safe Rust (`#![forbid(unsafe_code)]`) and injection-safe process invocation.
/// Supports both local drives and Windows UNC SMB paths (`\\server\share\...`).
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    if !path.exists() {
        return None;
    }

    #[cfg(windows)]
    {
        // GetDriveName cannot determine a drive from "." or a relative output
        // directory. Resolve it in the caller, before starting PowerShell.
        let path = std::path::absolute(path).ok()?;
        // Pass path via environment variable so it is never interpolated into shell text.
        let out = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$p = $env:WINGPV_FREE_SPACE_PATH; $fso = New-Object -ComObject Scripting.FileSystemObject; $dn = $fso.GetDriveName($p); if ($dn) { [uint64]$fso.GetDrive($dn).AvailableSpace }",
            ])
            .env("WINGPV_FREE_SPACE_PATH", path)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.trim().parse::<u64>().ok()
    }

    #[cfg(not(windows))]
    {
        // POSIX `df -k -P -- <path>`: 4th column of line 2 is Available 1024-byte blocks.
        let out = std::process::Command::new("df")
            .args(["-k", "-P", "--"])
            .arg(path)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let data_line = text.lines().nth(1)?;
        let avail_kb: u64 = data_line.split_whitespace().nth(3)?.parse().ok()?;
        avail_kb.checked_mul(1024)
    }
}

#[cfg(test)]
mod tests {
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
}
