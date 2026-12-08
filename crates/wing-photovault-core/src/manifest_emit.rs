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
                    let cutoff = Utc::now() - chrono::Duration::seconds(n.saturating_mul(m));
                    return Ok(cutoff.timestamp().saturating_mul(1_000_000_000));
                }
            }
        }
    }
    // 2. RFC3339
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.timestamp().saturating_mul(1_000_000_000));
    }
    // 3. YYYY-MM-DD (UTC midnight)
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        if let Some(ndt) = d.and_hms_opt(0, 0, 0) {
            return Ok(ndt.and_utc().timestamp().saturating_mul(1_000_000_000));
        }
    }
    // 4. Plain Unix epoch seconds
    if let Ok(secs) = trimmed.parse::<i64>() {
        if secs >= 0 {
            return Ok(secs.saturating_mul(1_000_000_000));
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
        exclude_paths: opts.exclude_paths.clone(),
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
        // If truncated early by --max-files, retain previously cached entries we did not reach yet
        if truncated_by_max {
            if let Some(prev) = prev_state.take() {
                for (k, v) in prev {
                    ns.entry(k).or_insert(v);
                }
            }
        }
        save_state_cache_atomic(cache_path, &ns)?;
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
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn emits_valid_jsonl_manifest_without_db() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("2026");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("IMG_0001.JPG"), b"dummy jpeg bytes").unwrap();
        fs::write(sub.join("IMG_0001.xmp"), b"<xmp/>").unwrap();
        fs::write(sub.join("._IMG_0001.JPG"), b"appledouble").unwrap();

        let opts = EmitManifestOptions {
            storage_id: "nas_backup_saturn".into(),
            root: tmp.path().to_path_buf(),
            hash_algo: HashAlgorithm::Blake3,
            partial_hash: true,
            native_exif: false,
            follow_symlinks: false,
            exclude_paths: vec![],
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            allowed_exts: None,
            state_cache: None,
            changed_since_ns: None,
        };

        let mut buf: Vec<u8> = Vec::new();
        let summary = emit_manifest_jsonl(&opts, &mut buf, |_| {}).unwrap();
        assert_eq!(summary.files_emitted, 2);
        assert_eq!(summary.errors, 0);

        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let rec: ScanManifestRecord = serde_json::from_str(line).unwrap();
            assert_eq!(rec.storage_id, "nas_backup_saturn");
            assert!(rec.validate().is_ok());
        }
    }

    #[test]
    fn state_cache_and_changed_since_enable_incremental_emission() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("2026");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("IMG_0001.JPG"), b"photo-one").unwrap();
        fs::write(sub.join("IMG_0002.JPG"), b"photo-two").unwrap();
        let cache_path = tmp.path().join("state.tsv");

        let opts = EmitManifestOptions {
            storage_id: "nas_backup_saturn".into(),
            root: sub.clone(),
            hash_algo: HashAlgorithm::Blake3,
            partial_hash: true,
            native_exif: false,
            follow_symlinks: false,
            exclude_paths: vec![],
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            allowed_exts: None,
            state_cache: Some(cache_path.clone()),
            changed_since_ns: None,
        };

        // Run 1: emits both files and persists TSV state cache
        let mut buf1 = Vec::new();
        let s1 = emit_manifest_jsonl(&opts, &mut buf1, |_| {}).unwrap();
        assert_eq!(s1.files_emitted, 2);
        assert_eq!(s1.files_skipped_unchanged, 0);
        assert!(cache_path.exists());

        // Run 2: skips both unchanged files (0 bytes hashed)
        let mut buf2 = Vec::new();
        let s2 = emit_manifest_jsonl(&opts, &mut buf2, |_| {}).unwrap();
        assert_eq!(s2.files_emitted, 0);
        assert_eq!(s2.files_skipped_unchanged, 2);
        assert_eq!(s2.bytes_hashed, 0);

        // Run 3: add 1 new file -> emits ONLY the new file
        fs::write(sub.join("IMG_0003.JPG"), b"photo-three").unwrap();
        let mut buf3 = Vec::new();
        let s3 = emit_manifest_jsonl(&opts, &mut buf3, |_| {}).unwrap();
        assert_eq!(s3.files_emitted, 1);
        assert_eq!(s3.files_skipped_unchanged, 2);

        // --changed-since parsing & future cutoff skips all files with O(1) RAM
        assert!(parse_changed_since_ns("24h").is_ok());
        assert!(parse_changed_since_ns("7d").is_ok());
        assert!(parse_changed_since_ns("2026-12-01").is_ok());
        assert!(parse_changed_since_ns("not-a-date").is_err());

        let mut opts_since = opts.clone();
        opts_since.state_cache = None;
        opts_since.changed_since_ns = Some(i64::MAX);
        let mut buf4 = Vec::new();
        let s4 = emit_manifest_jsonl(&opts_since, &mut buf4, |_| {}).unwrap();
        assert_eq!(s4.files_emitted, 0);
        assert_eq!(s4.files_skipped_unchanged, 3);
    }

    #[test]
    fn changed_since_skip_does_not_poison_state_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("2026");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("IMG_0001.JPG"), b"photo-one").unwrap();
        fs::write(sub.join("IMG_0002.JPG"), b"photo-two").unwrap();
        let cache_path = tmp.path().join("state.tsv");

        // Run 1: combined --changed-since (future cutoff) + --state-cache skips both files
        let opts_combined = EmitManifestOptions {
            storage_id: "nas_backup_saturn".into(),
            root: sub.clone(),
            hash_algo: HashAlgorithm::Blake3,
            partial_hash: true,
            native_exif: false,
            follow_symlinks: false,
            exclude_paths: vec![],
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            allowed_exts: None,
            state_cache: Some(cache_path.clone()),
            changed_since_ns: Some(i64::MAX),
        };
        let mut buf1 = Vec::new();
        let s1 = emit_manifest_jsonl(&opts_combined, &mut buf1, |_| {}).unwrap();
        assert_eq!(s1.files_emitted, 0);
        assert_eq!(s1.files_skipped_unchanged, 2);

        // Run 2: subsequent --state-cache run WITHOUT --changed-since must STILL emit both files
        let mut opts_cache_only = opts_combined;
        opts_cache_only.changed_since_ns = None;
        let mut buf2 = Vec::new();
        let s2 = emit_manifest_jsonl(&opts_cache_only, &mut buf2, |_| {}).unwrap();
        assert_eq!(s2.files_emitted, 2);
        assert_eq!(s2.files_skipped_unchanged, 0);
    }
}
