use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui;
use serde::Deserialize;
use wing_photovault_core::platform::{detect_candidate_drives, DetectedDrive};

/// Deserialized JSON output of `wingpv check --format json`.
/// Keeps the UI strictly decoupled from SQLite (UI/Core separation invariant).
#[derive(Debug, Clone, Deserialize)]
pub struct CheckReport {
    pub db_path: String,
    pub total_assets: i64,
    pub total_contents: u64,
    pub total_bytes: u64,
    pub backed_up_contents: u64,
    pub backed_up_percent: f64,
    pub backed_up_2plus_contents: u64,
    pub backed_up_2plus_percent: f64,
    pub unbacked_contents: u64,
    pub unbacked_bytes: u64,
    pub unbacked_by_storage: Vec<UnbackedByStorage>,
    pub missing_files: i64,
    pub recent_failed_journal: usize,
    pub incomplete_journal: usize,
    pub storages: Vec<CheckStorageItem>,
    pub recommendations: Vec<RecommendedAction>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckStorageItem {
    pub storage_id: String,
    pub tier: String,
    pub media_type: String,
    pub access_mode: String,
    pub backup_mode: String,
    pub online: bool,
    pub present_files: i64,
    pub missing_files: i64,
    pub present_bytes: i64,
    pub root_path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UnbackedByStorage {
    pub storage_id: String,
    pub contents: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RecommendedAction {
    pub command: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct CheckSnapshot {
    revision: u64,
    pub loading: bool,
    pub report: Option<CheckReport>,
    pub error: Option<String>,
}

/// Non-blocking background fetcher for `wingpv check --format json`.
/// Runs independently of the main `CommandRunner` so refreshing the dashboard never
/// clobbers active task output.
pub struct CheckFetcher {
    shared: Arc<Mutex<CheckSnapshot>>,
}

impl Default for CheckFetcher {
    fn default() -> Self {
        Self {
            shared: Arc::new(Mutex::new(CheckSnapshot::default())),
        }
    }
}

impl CheckFetcher {
    pub fn snapshot(&self) -> CheckSnapshot {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.revision = guard.revision.wrapping_add(1);
            guard.loading = false;
            guard.report = None;
            guard.error = None;
        }
    }

    pub fn refresh(&self, bin_path: PathBuf, config_path: PathBuf, ctx: egui::Context) {
        let revision = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.loading {
                return;
            }
            guard.loading = true;
            guard.report = None;
            guard.error = None;
            guard.revision
        };

        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let args = vec![
                "--config".to_string(),
                config_path.to_string_lossy().into_owned(),
                "--format".to_string(),
                "json".to_string(),
                "check".to_string(),
            ];

            let mut cmd = Command::new(&bin_path);
            cmd.arg(crate::CLI_PROTOCOL_ARG);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Some(cfg_dir) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if cfg_dir.is_dir() {
                    cmd.current_dir(cfg_dir);
                }
            }
            let outcome: Result<CheckReport, String> = cmd
                .args(&args)
                .env("NO_COLOR", "1")
                .env("CLICOLOR", "0")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|err| {
                    format!(
                        "wingpv の起動に失敗しました ({}): {err}",
                        bin_path.display()
                    )
                })
                .and_then(|output| {
                    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                    if !output.status.success() {
                        let detail = if !stderr.trim().is_empty() {
                            stderr.trim().to_string()
                        } else if !stdout.trim().is_empty() {
                            stdout.trim().to_string()
                        } else {
                            format!("exit {:?}", output.status.code())
                        };
                        return Err(detail);
                    }
                    parse_check_json(&stdout)
                });

            if let Ok(mut guard) = shared.lock() {
                if guard.revision != revision { return; }
                guard.loading = false;
                match outcome {
                    Ok(report) => {
                        guard.report = Some(report);
                        guard.error = None;
                    }
                    Err(err) => {
                        guard.error = Some(err);
                    }
                }
            }
            ctx.request_repaint();
        });
    }
}

pub fn parse_check_json(raw: &str) -> Result<CheckReport, String> {
    serde_json::from_str::<CheckReport>(raw)
        .map_err(|err| format!("check JSON の解析に失敗しました: {err}"))
}

#[derive(Default)]
struct StorageProbeState {
    /// Cached reachability per trimmed root path: `Some(true)` = online, `Some(false)` = offline, `None` = checking.
    results: HashMap<String, Option<bool>>,
    in_flight: HashSet<String>,
}

/// Non-blocking asynchronous reachability prober for storage root paths (especially SMB/UNC NAS shares).
/// Never blocks the UI thread on Windows SMB timeouts.
#[derive(Clone, Default)]
pub struct StorageProbe {
    shared: Arc<Mutex<StorageProbeState>>,
}

impl StorageProbe {
    /// Return cached status: `Some(true)` online, `Some(false)` offline, `None` checking/unknown.
    pub fn status(&self, root: &str) -> Option<bool> {
        let key = root.trim();
        if key.is_empty() {
            return Some(false);
        }
        self.shared
            .lock()
            .ok()
            .and_then(|g| g.results.get(key).copied().flatten())
    }

    pub fn is_checking(&self, root: &str) -> bool {
        let key = root.trim();
        if key.is_empty() {
            return false;
        }
        self.shared
            .lock()
            .map(|g| g.in_flight.contains(key))
            .unwrap_or(false)
    }

    /// Trigger background reachability probes for `roots` (one lightweight thread per unique path
    /// so an offline SMB share never delays local drives or online shares).
    pub fn probe_roots(&self, roots: Vec<String>, force_recheck: bool, ctx: egui::Context) {
        let mut to_spawn = Vec::new();
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            for raw in roots {
                let key = raw.trim().to_string();
                if key.is_empty() || guard.in_flight.contains(&key) {
                    continue;
                }
                if !force_recheck && guard.results.contains_key(&key) {
                    continue;
                }
                guard.in_flight.insert(key.clone());
                guard.results.insert(key.clone(), None);
                to_spawn.push(key);
            }
        }

        for root in to_spawn {
            let shared = Arc::clone(&self.shared);
            let ctx_clone = ctx.clone();
            thread::spawn(move || {
                let online = Path::new(&root).is_dir();
                if let Ok(mut guard) = shared.lock() {
                    guard.in_flight.remove(&root);
                    guard.results.insert(root, Some(online));
                }
                ctx_clone.request_repaint();
            });
        }
    }
}

#[derive(Default)]
struct DriveProbeState {
    loading: bool,
    initialized: bool,
    drives: Vec<DetectedDrive>,
}

/// Non-blocking asynchronous candidate drive detector for the setup wizard.
#[derive(Clone, Default)]
pub struct DriveProbe {
    shared: Arc<Mutex<DriveProbeState>>,
}

impl DriveProbe {
    pub fn snapshot(&self) -> (bool, bool, Vec<DetectedDrive>) {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        (guard.loading, guard.initialized, guard.drives.clone())
    }

    pub fn refresh(&self, ctx: egui::Context) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.loading {
                return;
            }
            guard.loading = true;
        }
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let detected = detect_candidate_drives();
            if let Ok(mut guard) = shared.lock() {
                guard.loading = false;
                guard.initialized = true;
                guard.drives = detected;
            }
            ctx.request_repaint();
        });
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wingpv_check_json_payload() {
        let sample = r#"{
            "db_path": "./wing-photovault.db",
            "total_assets": 220451,
            "total_contents": 420019,
            "total_bytes": 10248191152000,
            "backed_up_contents": 419000,
            "backed_up_percent": 99.75,
            "backed_up_2plus_contents": 200000,
            "backed_up_2plus_percent": 47.61,
            "unbacked_contents": 1019,
            "unbacked_bytes": 42949672960,
            "unbacked_by_storage": [
                {"storage_id": "ssd_hot_j", "contents": 1019, "bytes": 42949672960}
            ],
            "missing_files": 3,
            "recent_failed_journal": 1,
            "incomplete_journal": 0,
            "storages": [
                {
                    "storage_id": "ssd_hot_j",
                    "tier": "hot",
                    "media_type": "nvme",
                    "access_mode": "managed",
                    "backup_mode": "none",
                    "online": true,
                    "present_files": 12000,
                    "missing_files": 0,
                    "present_bytes": 536870912000,
                    "root_path": "J:\\Pictures"
                }
            ],
            "recommendations": [
                {
                    "command": "wingpv backup",
                    "reason": "未バックアップ 1019 件を同期"
                }
            ]
        }"#;

        let report = parse_check_json(sample).expect("valid check JSON");
        assert_eq!(report.total_assets, 220451);
        assert_eq!(report.unbacked_contents, 1019);
        assert_eq!(report.storages.len(), 1);
        assert!(report.storages[0].online);
        assert_eq!(report.recommendations[0].command, "wingpv backup");
        assert_eq!(human_bytes(report.unbacked_bytes), "40.00 GiB");
    }
}
