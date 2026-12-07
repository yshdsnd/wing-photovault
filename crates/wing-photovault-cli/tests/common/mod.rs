#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::UNIX_EPOCH;
use tempfile::TempDir;

pub const ALL_STORAGE_IDS: &[&str] = &[
    "ssd_hot",
    "ssd_warm",
    "hdd_archive",
    "nas_backup",
    "nas_ext_ro",
];

pub const PHOTO_EXTS: &[&str] = &[
    "jpg", "jpeg", "cr2", "cr3", "dng", "arw", "nef", "raf", "orf", "rw2", "tif", "tiff", "png",
    "heic", "heif", "webp",
];

pub fn wingpv_bin() -> &'static str {
    env!("CARGO_BIN_EXE_wingpv")
}

/// Isolated multi-tier photo vault sandbox for end-to-end tests.
///
/// Mirrors a real multi-tier setup (`hot` / `warm` / `archive` / managed `backup` /
/// `read_only` external `backup`) while keeping every file and SQLite DB inside a
/// disposable temporary directory. Set `WINGPV_KEEP_TEST_DIR=1` to inspect the
/// sandbox after a run.
pub struct TestVault {
    _temp: Option<TempDir>,
    pub root_dir: PathBuf,
    pub db_path: PathBuf,
    pub config_path: PathBuf,
    pub ssd_hot: PathBuf,
    pub ssd_warm: PathBuf,
    pub hdd_archive: PathBuf,
    pub nas_backup: PathBuf,
    pub nas_ext_ro: PathBuf,
    pub import_src: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VaultSnapshot {
    pub files: BTreeMap<String, (u64, u128)>,
    pub stats_json: String,
    pub quarantine_json: String,
    pub trash_json: String,
}

impl TestVault {
    pub fn new(label: &str) -> Self {
        let keep = std::env::var("WINGPV_KEEP_TEST_DIR")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        let (temp_opt, root_dir) = if keep {
            let dir = std::env::temp_dir().join(format!(
                "wingpv-e2e-{}-{}",
                label,
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
            ));
            fs::create_dir_all(&dir).unwrap();
            (None, dir)
        } else {
            let td = tempfile::Builder::new()
                .prefix(&format!("wingpv-e2e-{label}-"))
                .tempdir()
                .unwrap();
            let path = td.path().to_path_buf();
            (Some(td), path)
        };

        let db_path = root_dir.join("test_vault.db");
        let config_path = root_dir.join("wing-photovault.toml");
        let ssd_hot = root_dir.join("ssd_hot");
        let ssd_warm = root_dir.join("ssd_warm");
        let hdd_archive = root_dir.join("hdd_archive");
        let nas_backup = root_dir.join("nas_backup");
        let nas_ext_ro = root_dir.join("nas_ext_ro");
        let import_src = root_dir.join("import_src");

        for dir in [
            &ssd_hot,
            &ssd_warm,
            &hdd_archive,
            &nas_backup,
            &nas_ext_ro,
            &import_src,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        let cfg = format!(
            r#"
[host]
id = "e2e-test-host"
name = "E2E Test Host"

[general]
db_path = '{}'

[exif]
backend = "native"

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-nvme-1"

[[storages]]
id = "ssd_warm"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-ssd-2"

[[storages]]
id = "hdd_archive"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd-3"

[[storages]]
id = "nas_backup"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-managed-1"

[[storages]]
id = "nas_ext_ro"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "nas-ext-2"
"#,
            db_path.display(),
            ssd_hot.display(),
            ssd_warm.display(),
            hdd_archive.display(),
            nas_backup.display(),
            nas_ext_ro.display(),
        );
        fs::write(&config_path, cfg).unwrap();

        let vault = Self {
            _temp: temp_opt,
            root_dir,
            db_path,
            config_path,
            ssd_hot,
            ssd_warm,
            hdd_archive,
            nas_backup,
            nas_ext_ro,
            import_src,
        };
        vault.run_ok(&["db", "init"]);
        vault
    }

    pub fn storage_root(&self, id: &str) -> &Path {
        match id {
            "ssd_hot" => &self.ssd_hot,
            "ssd_warm" => &self.ssd_warm,
            "hdd_archive" => &self.hdd_archive,
            "nas_backup" => &self.nas_backup,
            "nas_ext_ro" => &self.nas_ext_ro,
            other => panic!("unknown storage id: {other}"),
        }
    }

    pub fn write_file(&self, storage_id: &str, rel_path: &str, bytes: &[u8]) -> PathBuf {
        let full = self.storage_root(storage_id).join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, bytes).unwrap();
        full
    }

    pub fn copy_from(&self, src: &Path, storage_id: &str, rel_path: &str) -> PathBuf {
        let full = self.storage_root(storage_id).join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::copy(src, &full).unwrap_or_else(|e| {
            panic!(
                "failed to copy {} -> {}: {e}",
                src.display(),
                full.display()
            )
        });
        full
    }

    pub fn run(&self, args: &[&str]) -> Output {
        Command::new(wingpv_bin())
            .arg("--config")
            .arg(&self.config_path)
            .arg("--lang")
            .arg("en")
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn wingpv {:?}: {e}", args))
    }

    pub fn run_ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "wingpv {:?} failed (status={:?})\n--- stdout ---\n{}\n--- stderr ---\n{}",
            args,
            out.status.code(),
            stdout,
            stderr
        );
        stdout
    }

    pub fn run_ok_text(&self, args: &[&str]) -> String {
        let stdout = self.run_ok(args);
        assert_vault_path_format(&stdout, ALL_STORAGE_IDS);
        stdout
    }

    pub fn run_json(&self, args: &[&str]) -> serde_json::Value {
        let mut full_args = vec!["--format", "json"];
        full_args.extend_from_slice(args);
        let stdout = self.run_ok(&full_args);
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "wingpv {:?} emitted invalid JSON: {e}\n--- stdout ---\n{}",
                full_args, stdout
            )
        })
    }

    pub fn run_err(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            !out.status.success(),
            "expected wingpv {:?} to fail, but it succeeded!\n--- stdout ---\n{}\n--- stderr ---\n{}",
            args,
            stdout,
            stderr
        );
        format!("{stdout}\n{stderr}")
    }

    /// Verifies that every present photo file on disk in `storage_id` matches
    /// the exact set of present DB rows returned by `wingpv find <storage_id>`.
    pub fn assert_disk_matches_db(&self, storage_id: &str) {
        let root = self.storage_root(storage_id);
        let mut disk_files = BTreeSet::new();
        collect_managed_photo_paths(root, root, &mut disk_files);

        let rows = self.run_json(&["find", storage_id, "--limit", "1000"]);
        let arr = rows.as_array().expect("find JSON should be an array");
        let mut db_files = BTreeSet::new();
        for row in arr {
            let st = row["storage_id"].as_str().unwrap_or("");
            assert_eq!(
                st, storage_id,
                "find {storage_id} returned row for unexpected storage {st}"
            );
            let rel = row["rel_path"].as_str().expect("rel_path missing");
            db_files.insert(rel.replace('\\', "/"));
        }

        assert_eq!(
            disk_files, db_files,
            "Disk <-> DB mismatch on storage '{storage_id}'!\nOnly on disk: {:?}\nOnly in DB  : {:?}",
            disk_files.difference(&db_files).collect::<Vec<_>>(),
            db_files.difference(&disk_files).collect::<Vec<_>>(),
        );
    }

    pub fn assert_all_storages_match_db(&self) {
        for &st in ALL_STORAGE_IDS {
            self.assert_disk_matches_db(st);
        }
    }

    pub fn snapshot(&self) -> VaultSnapshot {
        let mut files = BTreeMap::new();
        for &st in ALL_STORAGE_IDS {
            let root = self.storage_root(st);
            collect_all_files_snapshot(st, root, root, &mut files);
        }
        let stats_json = self.run_json(&["stats"]).to_string();
        let quarantine_json = self.run_json(&["quarantine"]).to_string();
        let trash_json = self.run_json(&["trash"]).to_string();
        VaultSnapshot {
            files,
            stats_json,
            quarantine_json,
            trash_json,
        }
    }

    /// Asserts that running `args` (a `--dry-run` / `-n` invocation) succeeds
    /// and mutates neither disk state across all storages nor persistent DB state.
    pub fn assert_dry_run_pure(&self, args: &[&str]) -> String {
        let before = self.snapshot();
        let stdout = self.run_ok_text(args);
        let after = self.snapshot();
        assert_eq!(
            before, after,
            "Dry-run purity violation for `wingpv {:?}`!",
            args
        );
        stdout
    }
}

/// Checks that any `<storage_id>:<rel_path>` display in human-readable CLI output
/// uses the canonical leading slash (`<storage_id>:/<rel_path>`).
pub fn assert_vault_path_format(text: &str, storage_ids: &[&str]) {
    for line in text.lines() {
        for &st in storage_ids {
            let needle = format!("{st}:");
            let mut search_from = 0;
            while let Some(pos) = line[search_from..].find(&needle) {
                let abs_pos = search_from + pos;
                let after = &line[abs_pos + needle.len()..];
                // Ignore key-value labels like `ssd_hot: 3 files` (space after colon)
                // or end-of-line / closing punctuation.
                if let Some(first_ch) = after.chars().next() {
                    let is_path_like = first_ch.is_ascii_alphanumeric() || first_ch == '_';
                    if is_path_like {
                        // Allow only if preceded by non-identifier boundary so we don't match substrings
                        let prev_ok = abs_pos == 0
                            || !line[..abs_pos]
                                .chars()
                                .last()
                                .unwrap()
                                .is_ascii_alphanumeric();
                        if prev_ok {
                            // Make sure it's actually a path (contains `/` or `.` before whitespace)
                            let token = after.split_whitespace().next().unwrap_or("");
                            if token.contains('/') || token.contains('.') {
                                panic!(
                                    "Non-canonical vault path (missing leading '/') for '{st}' in line:\n  {line}"
                                );
                            }
                        }
                    }
                }
                search_from = abs_pos + needle.len();
            }
        }
    }
}

fn collect_managed_photo_paths(base: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_managed_photo_paths(base, &path, out);
        } else if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if PHOTO_EXTS.contains(&ext.as_str()) {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel);
            }
        }
    }
}

fn collect_all_files_snapshot(
    storage_id: &str,
    base: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, (u64, u128)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_all_files_snapshot(storage_id, base, &path, out);
        } else if let Ok(meta) = fs::metadata(&path) {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            out.insert(format!("{storage_id}:/{rel}"), (meta.len(), mtime));
        }
    }
}
