use std::collections::HashSet;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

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
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EmitManifestSummary {
    pub storage_id: String,
    pub root: String,
    pub files_emitted: u64,
    pub bytes_hashed: u64,
    pub errors: u64,
    pub elapsed_ms: u128,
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
    F: FnMut(u64, u64),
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
        volume_id: None,
        priority: None,
        io_workers: None,
        exclude_paths: opts.exclude_paths.clone(),
    };

    let mut summary = EmitManifestSummary {
        storage_id: opts.storage_id.clone(),
        root: opts.root.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut since_cooldown = 0usize;
    let mut write_err: Option<io::Error> = None;

    walk_storage_files(&walker_cfg, &allowed_exts, opts.follow_symlinks, |ev| {
        if let Some(max_n) = opts.max_files {
            if summary.files_emitted as usize >= max_n {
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
        on_progress(summary.files_emitted, summary.bytes_hashed);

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
        };

        let mut buf: Vec<u8> = Vec::new();
        let summary = emit_manifest_jsonl(&opts, &mut buf, |_, _| {}).unwrap();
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
}
