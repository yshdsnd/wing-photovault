use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;

use crate::config::{GeneralConfig, StorageConfig};
use crate::hashing::hash_file;
use crate::metadata::extract_native;
use crate::model::{
    is_sidecar_extension, AccessMode, BackupMode, HashAlgorithm, MediaType, ScanManifestRecord,
    StorageTier,
};
use crate::scanner::walk_storage_files;

/// EOF sentinel emitted after all manifest records when `--wait-cache-ack` is enabled.
/// The sender persists `--state-cache` only after reading `"ACK\n"` from stdin following this line.
pub const REMOTE_MANIFEST_EOF_SENTINEL: &str = r#"{"_wingpv_eof":true}"#;

#[derive(Debug, Clone)]
pub struct EmitManifestOptions {
    pub storage_id: String,
    pub root: PathBuf,
    pub hash_algo: HashAlgorithm,
    pub partial_hash: bool,
    pub native_exif: bool,
    pub follow_symlinks: bool,
    pub exclude_paths: Vec<PathBuf>,
    pub cooldown_every: usize,
    pub cooldown_secs: u64,
    pub max_files: Option<usize>,
    pub allowed_exts: Option<HashSet<String>>,
    /// Optional lightweight TSV state cache (`size\tmtime_ns\trel_path`) for incremental emission.
    pub state_cache: Option<PathBuf>,
    /// Optional Unix timestamp in nanoseconds: skip files whose `max(ctime_ns, mtime_ns) < cutoff` (O(1) RAM).
    pub changed_since_ns: Option<i64>,
    /// When `true` (and `state_cache` is set with 0 errors), emit [`REMOTE_MANIFEST_EOF_SENTINEL`]
    /// and wait for `"ACK\n"` on stdin before committing `state_cache`.
    pub wait_cache_ack: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EmitProgress {
    pub scanned: u64,
    pub emitted: u64,
    pub skipped: u64,
    pub bytes_hashed: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EmitManifestSummary {
    pub storage_id: String,
    pub root: String,
    pub files_emitted: u64,
    pub files_skipped_unchanged: u64,
    pub bytes_hashed: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
}

/// Parse `--changed-since` into a Unix timestamp in nanoseconds:
/// - Relative duration: `"30m"`, `"24h"`, `"7d"`
/// - Date: `"2026-12-01"` (midnight UTC)
/// - RFC 3339 timestamp: `"2026-12-01T00:00:00Z"` / `"2026-12-01T09:00:00+09:00"`
/// - Unix epoch seconds: `"1764633600"`
pub fn parse_changed_since_ns(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--changed-since cannot be empty".to_string());
    }
    // 1. Relative duration suffix (m / h / d / s)
    if let Some(last) = trimmed.as_bytes().last().copied() {
        let mult_secs: Option<i64> = match last.to_ascii_lowercase() {
            b's' => Some(1),
            b'm' => Some(60),
            b'h' => Some(3_600),
            b'd' => Some(86_400),
            _ => None,
        };
        if let Some(m) = mult_secs {
            if let Ok(n) = trimmed[..trimmed.len() - 1].parse::<i64>() {
                if n > 0 {
                    let total_secs = n.checked_mul(m).ok_or_else(|| {
                        format!("--changed-since '{raw}' overflows seconds range")
                    })?;
                    let delta = chrono::TimeDelta::try_seconds(total_secs).ok_or_else(|| {
                        format!("--changed-since '{raw}' is out of supported duration range")
                    })?;
                    let cutoff = Utc::now().checked_sub_signed(delta).ok_or_else(|| {
                        format!("--changed-since '{raw}' is out of representable date range")
                    })?;
                    return cutoff.timestamp_nanos_opt().ok_or_else(|| {
                        format!("--changed-since '{raw}' is out of nanosecond timestamp range")
                    });
                }
            }
        }
    }
    // 2. RFC3339
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt.timestamp_nanos_opt().ok_or_else(|| {
            format!("--changed-since '{raw}' is out of nanosecond timestamp range")
        });
    }
    // 3. YYYY-MM-DD (UTC midnight)
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = d.and_hms_opt(0, 0, 0) {
            return ndt.and_utc().timestamp_nanos_opt().ok_or_else(|| {
                format!("--changed-since '{raw}' is out of nanosecond timestamp range")
            });
        }
    }
    // 4. Plain Unix epoch seconds
    if let Ok(secs) = trimmed.parse::<i64>() {
        if secs >= 0 {
            return secs.checked_mul(1_000_000_000).ok_or_else(|| {
                format!("--changed-since '{raw}' is out of nanosecond timestamp range")
            });
        }
    }
    Err(format!(
        "invalid --changed-since '{raw}' (expected e.g. '24h', '7d', '2026-12-01', RFC3339, or Unix seconds)"
    ))
}

fn load_state_cache(path: &Path) -> io::Result<HashMap<String, (u64, i64)>> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut map = HashMap::new();
    for line in reader.lines() {
        let line = line?;
        let mut parts = line.splitn(3, '\t');
        let Some(sz_s) = parts.next() else { continue };
        let Some(mt_s) = parts.next() else { continue };
        let Some(rel) = parts.next() else { continue };
        if let (Ok(sz), Ok(mt)) = (sz_s.parse::<u64>(), mt_s.parse::<i64>()) {
            map.insert(rel.to_string(), (sz, mt));
        }
    }
    Ok(map)
}

fn save_state_cache_atomic(path: &Path, state: &HashMap<String, (u64, i64)>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state-cache.tsv");
    let tmp_path = path.with_file_name(format!(".{fname}.tmp-{}", std::process::id()));
    {
        let f = File::create(&tmp_path)?;
        let mut w = BufWriter::new(f);
        for (rel, (sz, mt)) in state {
            // Skip any unexpected paths containing newlines/tabs
            if rel.contains('\n') || rel.contains('\r') || rel.contains('\t') {
                continue;
            }
            writeln!(w, "{sz}\t{mt}\t{rel}")?;
        }
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn default_allowed_exts() -> HashSet<String> {
    let gen_cfg = GeneralConfig::default();
    gen_cfg
        .image_exts
        .into_iter()
        .chain(gen_cfg.video_exts)
        .chain(gen_cfg.sidecar_exts)
        .map(|e| {
            let lower = e.trim().to_ascii_lowercase();
            if lower.starts_with('.') {
                lower
            } else {
                format!(".{lower}")
            }
        })
        .collect()
}

/// DB-less, O(1)-RAM streaming manifest emitter designed for low-memory 32-bit ARM NAS devices
/// (e.g. 512 MB RAM ASUSTOR NAS) as well as general read-only manifest generation.
///
/// Walks `opts.root` sequentially (avoiding HDD seek thrashing), computes hashes and optional
/// pure-Rust native EXIF, and writes one `ScanManifestRecord` JSONL line per file to `writer`.
pub fn emit_manifest_jsonl<W, F>(
    opts: &EmitManifestOptions,
    writer: &mut W,
    mut on_progress: F,
) -> io::Result<EmitManifestSummary>
where
    W: Write,
    F: FnMut(EmitProgress),
{
    let started = Instant::now();
    let allowed_exts = opts
        .allowed_exts
        .clone()
        .unwrap_or_else(default_allowed_exts);

    let walker_cfg = StorageConfig {
        id: opts.storage_id.clone(),
        root: opts.root.clone(),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: opts.exclude_paths.clone(),
        remote_scan: None,
    };

    let mut prev_state: Option<HashMap<String, (u64, i64)>> = match opts.state_cache.as_deref() {
        Some(path) => Some(load_state_cache(path)?),
        None => None,
    };
    let mut next_state: Option<HashMap<String, (u64, i64)>> = prev_state
        .as_ref()
        .map(|m| HashMap::with_capacity(m.len()));

    let mut summary = EmitManifestSummary {
        storage_id: opts.storage_id.clone(),
        root: opts.root.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut since_cooldown = 0usize;
    let mut write_err: Option<io::Error> = None;
    let mut truncated_by_max = false;

    walk_storage_files(&walker_cfg, &allowed_exts, opts.follow_symlinks, |ev| {
        if let Some(max_n) = opts.max_files {
            if summary.files_emitted as usize >= max_n {
                truncated_by_max = true;
                return ControlFlow::Break(());
            }
        }
        let f = match ev {
            Ok(file) => file,
            Err(_) => {
                summary.errors += 1;
                return ControlFlow::Continue(());
            }
        };

        // Fast incremental skip 1: --changed-since (O(1) RAM; checks max(ctime, mtime) so rsync-copied old photos are caught!)
        if let Some(cutoff_ns) = opts.changed_since_ns {
            let effective_ts = f.ctime_ns.unwrap_or(f.mtime_ns).max(f.mtime_ns);
            if effective_ts < cutoff_ns {
                summary.files_skipped_unchanged += 1;
                // Only preserve entries that were already emitted in `prev_state`;
                // never poison `--state-cache` with files skipped solely by `--changed-since`.
                if let (Some(prev), Some(ns)) = (prev_state.as_ref(), next_state.as_mut()) {
                    if prev.get(&f.rel_path) == Some(&(f.byte_size, f.mtime_ns)) {
                        ns.insert(f.rel_path, (f.byte_size, f.mtime_ns));
                    }
                }
                if summary.files_skipped_unchanged.is_multiple_of(256) {
                    on_progress(EmitProgress {
                        scanned: summary.files_emitted + summary.files_skipped_unchanged,
                        emitted: summary.files_emitted,
                        skipped: summary.files_skipped_unchanged,
                        bytes_hashed: summary.bytes_hashed,
                    });
                }
                return ControlFlow::Continue(());
            }
        }

        // Fast incremental skip 2: --state-cache (size + mtime_ns match)
        if let Some(prev) = prev_state.as_ref() {
            if prev.get(&f.rel_path) == Some(&(f.byte_size, f.mtime_ns)) {
                summary.files_skipped_unchanged += 1;
                if let Some(ns) = next_state.as_mut() {
                    ns.insert(f.rel_path, (f.byte_size, f.mtime_ns));
                }
                if summary.files_skipped_unchanged.is_multiple_of(256) {
                    on_progress(EmitProgress {
                        scanned: summary.files_emitted + summary.files_skipped_unchanged,
                        emitted: summary.files_emitted,
                        skipped: summary.files_skipped_unchanged,
                        bytes_hashed: summary.bytes_hashed,
                    });
                }
                return ControlFlow::Continue(());
            }
        }

        let hash = match hash_file(&f.abs_path, opts.hash_algo, opts.partial_hash) {
            Ok(h) => h,
            Err(_) => {
                summary.errors += 1;
                return ControlFlow::Continue(());
            }
        };

        let metadata = if opts.native_exif && !is_sidecar_extension(&f.ext) {
            extract_native(&f.abs_path, &f.ext)
        } else {
            None
        };

        if let Some(ns) = next_state.as_mut() {
            ns.insert(f.rel_path.clone(), (f.byte_size, f.mtime_ns));
        }

        let rec = ScanManifestRecord {
            storage_id: opts.storage_id.clone(),
            rel_path: f.rel_path,
            file_name: f.file_name,
            file_stem: f.file_stem,
            ext: f.ext,
            byte_size: f.byte_size,
            mtime_ns: f.mtime_ns,
            ctime_ns: f.ctime_ns,
            media_kind: f.media_kind,
            format: f.format,
            hash_algo: hash.algorithm,
            hash_hex: hash.hash_hex,
            partial_hash: hash.partial_hash,
            metadata,
        };

        match serde_json::to_string(&rec) {
            Ok(line) => {
                if let Err(err) = writeln!(writer, "{line}") {
                    write_err = Some(err);
                    return ControlFlow::Break(());
                }
            }
            Err(err) => {
                write_err = Some(io::Error::other(err));
                return ControlFlow::Break(());
            }
        }

        summary.files_emitted += 1;
        summary.bytes_hashed += hash.bytes_read;
        since_cooldown += 1;
        on_progress(EmitProgress {
            scanned: summary.files_emitted + summary.files_skipped_unchanged,
            emitted: summary.files_emitted,
            skipped: summary.files_skipped_unchanged,
            bytes_hashed: summary.bytes_hashed,
        });

        if opts.cooldown_every > 0
            && opts.cooldown_secs > 0
            && since_cooldown >= opts.cooldown_every
        {
            let _ = writer.flush();
            thread::sleep(Duration::from_secs(opts.cooldown_secs));
            since_cooldown = 0;
        }

        ControlFlow::Continue(())
    });

    if let Some(err) = write_err {
        return Err(err);
    }
    writer.flush()?;

    if let (Some(cache_path), Some(mut ns)) = (opts.state_cache.as_deref(), next_state) {
        // Never persist state cache when any file failed to walk/hash; otherwise failed runs
        // would hide emitted files that the receiver may have rolled back or never committed.
        if summary.errors == 0 {
            // If truncated early by --max-files, retain previously cached entries we did not reach yet
            if truncated_by_max {
                if let Some(prev) = prev_state.take() {
                    for (k, v) in prev {
                        ns.entry(k).or_insert(v);
                    }
                }
            }
            if opts.wait_cache_ack {
                writeln!(writer, "{REMOTE_MANIFEST_EOF_SENTINEL}")?;
                writer.flush()?;
                let stdin = io::stdin();
                let mut ack_buf = Vec::new();
                let _ = io::Read::take(stdin.lock(), 64).read_until(b'\n', &mut ack_buf);
                if ack_buf.as_slice().trim_ascii() == b"ACK" {
                    save_state_cache_atomic(cache_path, &ns)?;
                }
            } else {
                save_state_cache_atomic(cache_path, &ns)?;
            }
        }
    }

    summary.elapsed_ms = started.elapsed().as_millis();
    Ok(summary)
}

pub fn validate_emit_root(root: &Path) -> Result<(), String> {
    if !root.is_dir() {
        return Err(format!(
            "source directory does not exist or is not a directory: {}",
            root.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
