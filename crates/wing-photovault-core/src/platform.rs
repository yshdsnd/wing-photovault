//! OS-specific drive / mount-point discovery helpers for the interactive setup wizard.
//! Strictly safe Rust (`#![forbid(unsafe_code)]`) with graceful fallback on all platforms.

use std::path::{Path, PathBuf};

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
