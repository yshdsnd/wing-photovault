//! Comment-preserving TOML configuration editing and role presets for `wingpv setup`.

use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::config::{Config, StorageConfig};
use crate::error::{CoreError, CoreResult};
use crate::model::{AccessMode, BackupMode, MediaType, StorageTier};
use crate::platform::{sanitize_id_token, suggest_path_token};

/// User-friendly storage purpose presets shown in `wingpv setup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePurpose {
    /// Working / recent photos (hot, managed, backup_mode=none)
    WorkingHot,
    /// Secondary SSD storage (warm, managed, backup_mode=none)
    StorageWarm,
    /// Long-term HDD archive (archive, managed, backup_mode=none)
    ArchiveCold,
    /// Managed backup destination written by WING (backup, managed, backup_mode=managed)
    ManagedBackup,
    /// Externally managed read-only backup (backup, read_only, backup_mode=external)
    ExternalBackup,
}

impl StoragePurpose {
    pub const ALL: [StoragePurpose; 5] = [
        StoragePurpose::WorkingHot,
        StoragePurpose::StorageWarm,
        StoragePurpose::ArchiveCold,
        StoragePurpose::ManagedBackup,
        StoragePurpose::ExternalBackup,
    ];

    pub fn label_ja(self) -> &'static str {
        match self {
            Self::WorkingHot => "作業用（よく見る・最近の写真 / hot）",
            Self::StorageWarm => "保管用（たまに見る・サブ SSD / warm）",
            Self::ArchiveCold => "長期保管用（HDD アーカイブ / archive）",
            Self::ManagedBackup => "バックアップ先（WING が書き込んで管理 / backup・managed）",
            Self::ExternalBackup => {
                "他の仕組みで管理しているバックアップ（読むだけ / backup・read_only）"
            }
        }
    }

    pub fn to_technical(self) -> (StorageTier, AccessMode, BackupMode) {
        match self {
            Self::WorkingHot => (StorageTier::Hot, AccessMode::Managed, BackupMode::None),
            Self::StorageWarm => (StorageTier::Warm, AccessMode::Managed, BackupMode::None),
            Self::ArchiveCold => (StorageTier::Archive, AccessMode::Managed, BackupMode::None),
            Self::ManagedBackup => (StorageTier::Backup, AccessMode::Managed, BackupMode::Managed),
            Self::ExternalBackup => (
                StorageTier::Backup,
                AccessMode::ReadOnly,
                BackupMode::External,
            ),
        }
    }

    pub fn from_storage(s: &StorageConfig) -> Self {
        match (s.tier, s.backup_mode) {
            (StorageTier::Backup, BackupMode::External) => Self::ExternalBackup,
            (StorageTier::Backup, _) => Self::ManagedBackup,
            (StorageTier::Warm, _) => Self::StorageWarm,
            (StorageTier::Archive, _) => Self::ArchiveCold,
            _ => Self::WorkingHot,
        }
    }

    pub fn default_id_prefix(self, media: MediaType) -> &'static str {
        match self {
            Self::WorkingHot => match media {
                MediaType::Hdd => "hdd_hot",
                _ => "ssd_hot",
            },
            Self::StorageWarm => match media {
                MediaType::Hdd => "hdd_warm",
                _ => "ssd_warm",
            },
            Self::ArchiveCold => "hdd_archive",
            Self::ManagedBackup | Self::ExternalBackup => match media {
                MediaType::Nas => "nas_backup",
                MediaType::Removable => "usb_backup",
                _ => "backup",
            },
        }
    }
}

/// Suggest a unique storage ID based on purpose, media, path, and existing storage IDs.
pub fn suggest_storage_id(
    purpose: StoragePurpose,
    media: MediaType,
    root: &Path,
    existing_ids: &[String],
) -> String {
    let prefix = purpose.default_id_prefix(media);
    let token = suggest_path_token(root);
    let base = format!("{prefix}_{token}");
    if !existing_ids.iter().any(|id| id == &base) {
        return base;
    }
    for n in 2..100 {
        let candidate = format!("{base}_{n}");
        if !existing_ids.iter().any(|id| id == &candidate) {
            return candidate;
        }
    }
    base
}

/// Suggest a default `failure_domain` string from host ID, media, and root path.
pub fn suggest_failure_domain(host_id: &str, media: MediaType, root: &Path) -> String {
    let token = suggest_path_token(root);
    if media == MediaType::Nas {
        format!("nas-{token}")
    } else {
        let host = sanitize_id_token(host_id);
        let host = if host.is_empty() { "host" } else { &host };
        format!("{host}-{}-{token}", media.as_str())
    }
}

/// Apply `new_cfg` to an optional existing TOML document while preserving existing comments,
/// formatting, `[exif.lens_aliases]`, `[stats.*]`, and untouched sections.
pub fn render_config_preserving_comments(
    existing_toml: Option<&str>,
    new_cfg: &Config,
) -> CoreResult<String> {
    new_cfg.validate()?;

    let mut doc: DocumentMut = if let Some(raw) = existing_toml {
        raw.parse::<DocumentMut>().map_err(|err| {
            CoreError::ConfigInvalid(format!("failed to parse existing TOML for editing: {err}"))
        })?
    } else {
        starter_template_toml(new_cfg)
            .parse::<DocumentMut>()
            .map_err(|err| {
                CoreError::ConfigInvalid(format!("internal starter TOML error: {err}"))
            })?
    };

    // Update [host]
    let host_tbl = ensure_table(&mut doc, "host");
    host_tbl["id"] = toml_edit::value(new_cfg.host.id.clone());
    host_tbl["name"] = toml_edit::value(new_cfg.host.name.clone());

    // Update [general].db_path & lang
    let gen_tbl = ensure_table(&mut doc, "general");
    gen_tbl["db_path"] = toml_edit::value(new_cfg.general.db_path.to_string_lossy().into_owned());
    if gen_tbl.contains_key("lang") || new_cfg.general.lang != "auto" {
        gen_tbl["lang"] = toml_edit::value(new_cfg.general.lang.clone());
    }

    // Reconcile [[storages]] in-place where IDs match so comments on untouched storages stay intact.
    let mut existing_tables: Vec<(Option<String>, Table)> = Vec::new();
    if let Some(Item::ArrayOfTables(arr)) = doc.get("storages") {
        for tbl in arr.iter() {
            let id = tbl
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            existing_tables.push((id, tbl.clone()));
        }
    }

    let mut rebuilt = ArrayOfTables::new();
    for st in &new_cfg.storages {
        let mut tbl = existing_tables
            .iter()
            .find(|(id, _)| id.as_deref() == Some(st.id.as_str()))
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        write_storage_to_table(&mut tbl, st);
        rebuilt.push(tbl);
    }

    if rebuilt.is_empty() {
        doc.remove("storages");
    } else {
        doc["storages"] = Item::ArrayOfTables(rebuilt);
    }

    let rendered = doc.to_string();
    // Pre-flight parse & validate before returning
    let reparsed: Config = toml::from_str(&rendered).map_err(|err| {
        CoreError::ConfigInvalid(format!("generated TOML failed validation parse: {err}"))
    })?;
    reparsed.validate()?;

    Ok(rendered)
}

/// Safely write `new_cfg` to `path`:
/// 1. Validates `new_cfg` and renders comment-preserving TOML.
/// 2. If `path` exists, copies it to `<path>.bak`.
/// 3. Writes new content and re-validates via `Config::load(path)`.
/// 4. If write or reload fails, restores from `<path>.bak` (Fail Closed).
///
/// Returns `Ok(Some(backup_path))` when a `.bak` was created, or `Ok(None)` for a brand-new file.
pub fn save_config_safely(
    path: &Path,
    existing_toml: Option<&str>,
    new_cfg: &Config,
) -> CoreResult<Option<PathBuf>> {
    let rendered = render_config_preserving_comments(existing_toml, new_cfg)?;

    let backup_path = if path.exists() {
        let mut bak = path.as_os_str().to_os_string();
        bak.push(".bak");
        let bak_path = PathBuf::from(bak);
        fs::copy(path, &bak_path).map_err(|source| CoreError::Io {
            path: bak_path.clone(),
            source,
        })?;
        Some(bak_path)
    } else {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| CoreError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
        }
        None
    };

    if let Err(source) = fs::write(path, rendered.as_bytes()) {
        if let Some(bak) = &backup_path {
            let _ = fs::copy(bak, path);
        }
        return Err(CoreError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    if let Err(err) = Config::load(path) {
        if let Some(bak) = &backup_path {
            let _ = fs::copy(bak, path);
        }
        return Err(err);
    }

    Ok(backup_path)
}

fn ensure_table<'a>(doc: &'a mut DocumentMut, name: &str) -> &'a mut Table {
    if !doc.contains_key(name) || !doc[name].is_table() {
        doc[name] = Item::Table(Table::new());
    }
    doc[name].as_table_mut().expect("table ensured")
}

fn write_storage_to_table(tbl: &mut Table, st: &StorageConfig) {
    tbl["id"] = toml_edit::value(st.id.clone());
    tbl["root"] = toml_edit::value(st.root.to_string_lossy().into_owned());
    tbl["media"] = toml_edit::value(st.media.as_str());
    tbl["tier"] = toml_edit::value(st.tier.as_str());
    tbl["access_mode"] = toml_edit::value(st.access_mode.as_str());
    tbl["backup_mode"] = toml_edit::value(st.backup_mode.as_str());

    if let Some(domain) = st
        .failure_domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tbl["failure_domain"] = toml_edit::value(domain);
    } else {
        tbl.remove("failure_domain");
    }

    if let Some(vid) = st
        .volume_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tbl["volume_id"] = toml_edit::value(vid);
    } else {
        tbl.remove("volume_id");
    }

    if let Some(prio) = st.priority {
        tbl["priority"] = toml_edit::value(i64::from(prio));
    } else {
        tbl.remove("priority");
    }

    if let Some(workers) = st.io_workers {
        tbl["io_workers"] = toml_edit::value(workers as i64);
    } else {
        tbl.remove("io_workers");
    }

    if st.exclude_paths.is_empty() {
        if tbl.contains_key("exclude_paths") {
            tbl["exclude_paths"] = Item::Value(Value::Array(Array::new()));
        }
    } else {
        let mut arr = Array::new();
        for p in &st.exclude_paths {
            arr.push(p.to_string_lossy().into_owned());
        }
        tbl["exclude_paths"] = Item::Value(Value::Array(arr));
    }
}

fn starter_template_toml(cfg: &Config) -> String {
    format!(
        r#"# WING PhotoVault 設定ファイル（wingpv setup により生成）

[host]
id = "{}"
name = "{}"

[general]
db_path = "{}"
log_dir = "./logs"
lang = "{}"
image_exts = [".jpg", ".jpeg", ".cr3", ".cr2", ".crw", ".hif", ".heif", ".heic"]
video_exts = [".mp4", ".mov", ".m4v", ".avi"]
sidecar_exts = [".xmp", ".thm"]

[scan]
incremental = true
follow_symlinks = false

[hash]
algorithm = "blake3"
partial_hash_enabled = true

[performance]
nvme_io_workers = 4
ssd_io_workers = 2
hdd_io_workers = 1
nas_io_workers = 2
cpu_workers = 0
db_batch_size = 1000

[exif]
backend = "auto"
exiftool_path = ""
persistent_exiftool = true

[exif.lens_aliases]

[stats]
currency = "JPY"
"#,
        cfg.host.id.replace('"', ""),
        cfg.host.name.replace('"', ""),
        cfg.general.db_path.to_string_lossy().replace('\\', "/"),
        cfg.general.lang.replace('"', ""),
    )
}

#[cfg(test)]
mod tests;
