#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, BufWriter};
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use wing_photovault_core::manifest_emit::{
    emit_manifest_jsonl, parse_changed_since_ns, validate_emit_root, EmitManifestOptions,
};
use wing_photovault_core::model::HashAlgorithm;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum HashArg {
    Blake3,
    Sha256,
}

/// WING PhotoVault — Ultra-lightweight, DB-less, zero-C-dependency manifest scanner
/// designed for low-RAM 32-bit ARM NAS devices (e.g. ASUSTOR NAS with 512 MB RAM).
#[derive(Debug, Parser)]
#[command(name = "wingpv-agent", version, about)]
struct Cli {
    /// Source directory to scan (read-only)
    source: PathBuf,

    /// Storage ID written into each JSONL manifest record (e.g. nas_backup_saturn)
    #[arg(long)]
    storage: String,

    /// Output JSONL file path (streams to stdout if omitted)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Hash algorithm
    #[arg(long, value_enum, default_value_t = HashArg::Blake3)]
    hash: HashArg,

    /// Also extract pure-Rust native EXIF (JPEG/CR2/CR3/CRW-THM; no ExifTool required)
    #[arg(long)]
    native_exif: bool,

    /// Pause for `--cooldown-secs` every N files (HDD thermal protection)
    #[arg(long, default_value_t = 0)]
    cooldown_every: usize,

    /// Cooldown sleep duration in seconds
    #[arg(long, default_value_t = 0)]
    cooldown_secs: u64,

    /// Stop after emitting N files (useful for smoke tests)
    #[arg(long)]
    max_files: Option<usize>,

    /// Lightweight TSV state cache (`size\tmtime_ns\trel_path`) to skip unchanged files on incremental runs
    #[arg(long)]
    state_cache: Option<PathBuf>,

    /// Skip files whose `max(ctime, mtime)` is older than this cutoff (O(1) RAM; e.g. `24h`, `7d`, `2026-12-01`, RFC3339, or Unix seconds)
    #[arg(long)]
    changed_since: Option<String>,

    /// Exclude path prefix (repeatable)
    #[arg(long)]
    exclude: Vec<PathBuf>,

    /// Print progress every N files to stderr (0 = quiet)
    #[arg(long, default_value_t = 1000)]
    progress_every: u64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.storage.trim().is_empty() {
        anyhow::bail!("--storage must not be empty");
    }
    validate_emit_root(&cli.source).map_err(|e| anyhow::anyhow!(e))?;

    let changed_since_ns = match cli.changed_since.as_deref() {
        Some(raw) => Some(parse_changed_since_ns(raw).map_err(|e| anyhow::anyhow!(e))?),
        None => None,
    };

    let opts = EmitManifestOptions {
        storage_id: cli.storage.trim().to_string(),
        root: cli.source,
        hash_algo: match cli.hash {
            HashArg::Blake3 => HashAlgorithm::Blake3,
            HashArg::Sha256 => HashAlgorithm::Sha256,
        },
        partial_hash: true,
        native_exif: cli.native_exif,
        follow_symlinks: false,
        exclude_paths: cli.exclude,
        cooldown_every: cli.cooldown_every,
        cooldown_secs: cli.cooldown_secs,
        max_files: cli.max_files,
        allowed_exts: None,
        state_cache: cli.state_cache,
        changed_since_ns,
    };

    let progress_every = cli.progress_every;
    let on_progress = move |count: u64, bytes: u64| {
        if progress_every > 0 && count.is_multiple_of(progress_every) {
            eprintln!(
                "[wingpv-agent] emitted={} files ({:.1} MB)",
                count,
                bytes as f64 / (1024.0 * 1024.0)
            );
        }
    };

    let summary = match cli.output {
        Some(out_path) => {
            let file = File::create(&out_path)
                .with_context(|| format!("failed to create output file: {}", out_path.display()))?;
            let mut writer = BufWriter::new(file);
            emit_manifest_jsonl(&opts, &mut writer, on_progress)?
        }
        None => {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            emit_manifest_jsonl(&opts, &mut writer, on_progress)?
        }
    };

    eprintln!(
        "[wingpv-agent] done: storage={} emitted={} skipped={} bytes={:.2} MB errors={} elapsed={:.2}s",
        summary.storage_id,
        summary.files_emitted,
        summary.files_skipped_unchanged,
        summary.bytes_hashed as f64 / (1024.0 * 1024.0),
        summary.errors,
        summary.elapsed_ms as f64 / 1000.0
    );
    Ok(())
}
