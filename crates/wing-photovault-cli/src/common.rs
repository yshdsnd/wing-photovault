use std::path::Path;

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use tracing_subscriber::EnvFilter;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::model::HashAlgorithm;
use wing_photovault_db::Database;

pub(crate) fn init_logging(verbose: bool, quiet: bool) {
    let level = if quiet {
        "error"
    } else if verbose {
        "debug"
    } else {
        "info"
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

/// Format a catalog storage + relative path in canonical UNIX-style `<storage>:/<rel_path>` notation.
pub(crate) fn fmt_vault_path(storage_id: &str, rel_path: &str) -> String {
    let clean = rel_path.replace('\\', "/");
    let trimmed = clean.trim_start_matches('/');
    format!("{storage_id}:/{trimmed}")
}

/// Parse a CLI v2 target specifier `<storage_id>` or `<storage_id>:<rel_path>`.
///
/// - Rejects Windows drive-letter local paths such as `F:\Photos\...` (1-char prefix before `:`)
///   so they are never misread as catalog storage IDs.
/// - Normalizes `\` to `/` and strips leading `/` from the relative path part
///   (so `hdd_archive_f:/2017/...` and `hdd_archive_f:2017/...` are equivalent).
/// - When `storages` is non-empty, validates that the storage ID exists in config.
pub(crate) fn parse_storage_target(
    raw: &str,
    storages: &[StorageConfig],
) -> Result<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("storage target must not be empty");
    }

    let (storage_id, rel_opt) = match trimmed.find(':') {
        Some(idx) => {
            let head = &trimmed[..idx];
            let tail = &trimmed[idx + 1..];
            if head.len() == 1 && head.as_bytes()[0].is_ascii_alphabetic() {
                anyhow::bail!(
                    "'{}' looks like a local OS path, not a catalog storage target (use `<storage_id>` or `<storage_id>:<rel_path>`, e.g. `hdd_archive_f:2017/`)",
                    trimmed
                );
            }
            if head.is_empty() {
                anyhow::bail!(
                    "invalid storage target '{}': missing storage ID before ':'",
                    trimmed
                );
            }
            let norm = tail
                .replace('\\', "/")
                .trim_start_matches('/')
                .to_string();
            (
                head.to_string(),
                if norm.is_empty() { None } else { Some(norm) },
            )
        }
        None => (trimmed.to_string(), None),
    };

    if !storages.is_empty() && !storages.iter().any(|s| s.id == storage_id) {
        let known: Vec<&str> = storages.iter().map(|s| s.id.as_str()).collect();
        anyhow::bail!(
            "unknown storage ID '{}' (configured: {})",
            storage_id,
            known.join(", ")
        );
    }

    Ok((storage_id, rel_opt))
}

pub(crate) fn resolve_storage_only_target(
    config_path: &Path,
    target: Option<&str>,
    storage_flag: Option<&str>,
) -> Result<Option<String>> {
    match (target, storage_flag) {
        (Some(raw), flag) => {
            let storages = load_config_or_default(config_path)
                .map(|c| c.storages)
                .unwrap_or_default();
            let (st, path_opt) = parse_storage_target(raw, &storages)?;
            if let Some(p) = path_opt {
                anyhow::bail!(
                    "target '{}:{}' includes a relative path, but this command only accepts a storage ID (e.g. '{}')",
                    st,
                    p,
                    st
                );
            }
            if let Some(f) = flag {
                if f != st {
                    anyhow::bail!("conflicting storage targets: '{}' vs '--storage {}'", st, f);
                }
            }
            Ok(Some(st))
        }
        (None, Some(f)) => Ok(Some(f.to_string())),
        (None, None) => Ok(None),
    }
}

pub(crate) fn resolve_storage_and_path_target(
    config_path: &Path,
    target: Option<&str>,
    storage_flag: Option<&str>,
    path_flag: Option<&str>,
) -> Result<(Option<String>, Option<String>)> {
    let (t_storage, t_path) = match target {
        Some(raw) => {
            let storages = load_config_or_default(config_path)
                .map(|c| c.storages)
                .unwrap_or_default();
            let (st, rel) = parse_storage_target(raw, &storages)?;
            (Some(st), rel)
        }
        None => (None, None),
    };
    let final_storage = match (t_storage, storage_flag) {
        (Some(a), Some(b)) if a != b => {
            anyhow::bail!("conflicting storage targets: '{}' vs '--storage {}'", a, b);
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    };
    let final_path = match (t_path, path_flag) {
        (Some(a), Some(b)) if a != b => {
            anyhow::bail!("conflicting path targets: '{}' vs '{}'", a, b);
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    };
    Ok((final_storage, final_path))
}

pub(crate) fn normalize_cli_date_from(raw: &str) -> String {
    let s = raw.trim();
    match s.len() {
        4 => format!("{s}-01-01T00:00:00"),
        7 => format!("{s}-01T00:00:00"),
        10 => format!("{s}T00:00:00"),
        _ => s.to_string(),
    }
}

pub(crate) fn normalize_cli_date_to(raw: &str) -> String {
    let s = raw.trim();
    match s.len() {
        4 => format!("{s}-12-31T23:59:59"),
        7 => format!("{s}-31T23:59:59"),
        10 => format!("{s}T23:59:59"),
        _ => s.to_string(),
    }
}

/// Parse a relative duration (`10m`, `24h`, `7d`, `60s`) or local/RFC3339 date/time
/// (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS`, RFC3339) into an RFC3339 UTC string
/// suitable for comparing against `files.created_at` / `files.updated_at`.
pub(crate) fn parse_since_rfc3339(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        anyhow::bail!("timestamp/duration value cannot be empty");
    }
    let lower = s.to_ascii_lowercase();
    if let Some(num_str) = lower.strip_suffix('s') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::seconds(n)).to_rfc3339());
            }
        }
    }
    if let Some(num_str) = lower.strip_suffix('m') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::minutes(n)).to_rfc3339());
            }
        }
    }
    if let Some(num_str) = lower.strip_suffix('h') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::hours(n)).to_rfc3339());
            }
        }
    }
    if let Some(num_str) = lower.strip_suffix('d') {
        if let Ok(n) = num_str.parse::<i64>() {
            if n >= 0 {
                return Ok((chrono::Utc::now() - chrono::Duration::days(n)).to_rfc3339());
            }
        }
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&chrono::Utc).to_rfc3339());
    }
    let norm = normalize_cli_date_from(s);
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&norm, "%Y-%m-%dT%H:%M:%S") {
        use chrono::TimeZone;
        let utc_dt = chrono::Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|| chrono::Utc.from_utc_datetime(&naive));
        return Ok(utc_dt.to_rfc3339());
    }
    anyhow::bail!(
        "invalid time/duration '{raw}'; expected e.g. `10m`, `24h`, `7d`, `2026-12-07`, or RFC3339"
    );
}

pub(crate) fn load_config_or_default(path: &Path) -> Result<Config> {
    if path.exists() {
        Config::load(path).with_context(|| format!("failed to load config: {}", path.display()))
    } else {
        Ok(Config {
            host: Default::default(),
            general: Default::default(),
            scan: Default::default(),
            hash: Default::default(),
            performance: Default::default(),
            exif: Default::default(),
            stats: Default::default(),
            trash: Default::default(),
            storages: Vec::new(),
        })
    }
}


pub(crate) fn start_spinner(quiet: bool, msg: &str) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
    pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg} ({elapsed_precise})")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(std::time::Duration::from_millis(120));
    pb
}

pub(crate) fn refresh_summaries_with_spinner(db: &Database, quiet: bool) {
    let sp = start_spinner(quiet, "集計キャッシュを更新中...");
    let _ = db.refresh_standard_summaries();
    sp.finish_and_clear();
}


pub(crate) fn system_time_to_unix_ns(st: std::time::SystemTime) -> i64 {
    match st.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}


pub(crate) fn hash_algo_from_str(s: Option<&str>, fallback: HashAlgorithm) -> HashAlgorithm {
    match s.map(|v| v.to_ascii_lowercase()).as_deref() {
        Some("blake3") => HashAlgorithm::Blake3,
        Some("sha256") => HashAlgorithm::Sha256,
        _ => fallback,
    }
}


pub(crate) fn parse_size_bytes(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        anyhow::bail!("size value cannot be empty");
    }
    let idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num_str = s[..idx].trim();
    let unit_str = s[idx..].trim().to_ascii_lowercase();
    let num: f64 = num_str
        .parse()
        .with_context(|| format!("invalid size number in '{raw}' (expected e.g. `1TB`, `500GB`, `200GiB`)"))?;
    if !num.is_finite() || num <= 0.0 {
        anyhow::bail!("size must be a positive number (got '{raw}')");
    }
    let mult: f64 = match unit_str.as_str() {
        "" | "g" | "gb" => 1_000_000_000.0,
        "gib" => 1_073_741_824.0,
        "t" | "tb" => 1_000_000_000_000.0,
        "tib" => 1_099_511_627_776.0,
        "m" | "mb" => 1_000_000.0,
        "mib" => 1_048_576.0,
        "k" | "kb" => 1_000.0,
        "kib" => 1_024.0,
        "b" => 1.0,
        _ => anyhow::bail!("unknown size unit '{unit_str}' in '{raw}' (use B, KB, MB, GB, TB, KiB, MiB, GiB, TiB)"),
    };
    let bytes = num * mult;
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        anyhow::bail!("size value overflows u64: '{raw}'");
    }
    Ok(bytes.ceil() as u64)
}


pub(crate) fn prune_empty_parent_dirs(start_file: &Path, stop_root: &Path) {
    let mut cur = start_file.parent();
    while let Some(dir) = cur {
        if dir == stop_root || !dir.starts_with(stop_root) {
            break;
        }
        match std::fs::remove_dir(dir) {
            Ok(()) => cur = dir.parent(),
            Err(_) => break,
        }
    }
}


pub(crate) fn parse_hash_algo_str(raw: &str) -> HashAlgorithm {
    match raw.to_ascii_lowercase().as_str() {
        "sha256" => HashAlgorithm::Sha256,
        _ => HashAlgorithm::Blake3,
    }
}


pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1000.0 && idx < UNITS.len() - 1 {
        val /= 1000.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}


