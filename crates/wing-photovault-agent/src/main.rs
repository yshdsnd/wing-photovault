#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, BufWriter};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use wing_photovault_core::manifest_emit::{
    emit_manifest_jsonl, parse_changed_since_ns, validate_emit_root, EmitManifestOptions,
    EmitProgress,
};
use wing_photovault_core::model::HashAlgorithm;
use wing_photovault_core::progress::{JobEvent, JobEventEmitter, JobEventType};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum HashArg {
    Blake3,
    Sha256,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
enum ProgressFormat {
    Text,
    Jsonl,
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

    /// Progress format emitted to stderr (`text` or structured `jsonl` JobEvent)
    #[arg(long, value_enum, default_value_t = ProgressFormat::Text)]
    progress_format: ProgressFormat,

    /// Job ID stamped into structured JSONL progress events
    #[arg(long, default_value = "wingpv-agent")]
    job_id: String,

    /// Emit EOF sentinel and wait for `"ACK\n"` on stdin before saving `--state-cache`
    #[arg(long)]
    wait_cache_ack: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let storage_id = cli.storage.trim().to_string();
    if storage_id.is_empty() {
        anyhow::bail!("--storage must not be empty");
    }
    let job_id = cli.job_id.trim().to_string();
    if job_id.is_empty() {
        anyhow::bail!("--job-id must not be empty");
    }
    validate_emit_root(&cli.source).map_err(|e| anyhow::anyhow!(e))?;

    let changed_since_ns = match cli.changed_since.as_deref() {
        Some(raw) => Some(parse_changed_since_ns(raw).map_err(|e| anyhow::anyhow!(e))?),
        None => None,
    };

    let opts = EmitManifestOptions {
        storage_id: storage_id.clone(),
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
        wait_cache_ack: cli.wait_cache_ack,
    };

    let phase = format!("emitting:{storage_id}");
    let progress_format = cli.progress_format;
    let progress_every = cli.progress_every;
    let started = Instant::now();
    let mut last_report = Instant::now();
    let mut last_emitted_reported = 0u64;

    let mut jsonl_emitter = (progress_format == ProgressFormat::Jsonl)
        .then(|| JobEventEmitter::new(io::stderr()));
    if let Some(emitter) = jsonl_emitter.as_mut() {
        let mut ev = JobEvent::new(JobEventType::StateChanged, 0, &job_id, "remote-scan");
        ev.state = Some("running".to_string());
        ev.phase = Some(phase.clone());
        ev.storage_id = Some(storage_id.clone());
        ev.unit = Some("files".to_string());
        let _ = emitter.emit(ev);
    }

    let on_progress = |p: EmitProgress| {
        if progress_every == 0 {
            return;
        }
        let hit_count = p.emitted > 0
            && p.emitted.is_multiple_of(progress_every)
            && p.emitted != last_emitted_reported;
        let time_threshold = if progress_format == ProgressFormat::Jsonl {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(5)
        };
        let hit_time = last_report.elapsed() >= time_threshold;
        if hit_count || hit_time {
            let secs = started.elapsed().as_secs_f64().max(0.001);
            if let Some(emitter) = jsonl_emitter.as_mut() {
                let mut ev = JobEvent::new(JobEventType::Progress, 0, &job_id, "remote-scan");
                ev.phase = Some(phase.clone());
                ev.storage_id = Some(storage_id.clone());
                ev.done = p.emitted;
                ev.unit = Some("files".to_string());
                ev.bytes_done = p.bytes_hashed;
                ev.rate_bps = (secs > 0.05 && p.bytes_hashed > 0)
                    .then_some((p.bytes_hashed as f64 / secs) as u64);
                ev.message = Some(format!("scanned={} skipped={}", p.scanned, p.skipped));
                let _ = emitter.emit(ev);
            } else {
                let mb = p.bytes_hashed as f64 / (1024.0 * 1024.0);
                let mbps = mb / secs;
                eprintln!(
                    "[wingpv-agent] scanned={} emitted={} skipped={} ({:.1} MB, {:.1} MB/s, {:.0}s)",
                    p.scanned, p.emitted, p.skipped, mb, mbps, secs
                );
            }
            last_report = Instant::now();
            last_emitted_reported = p.emitted;
        }
    };

    let summary = match cli.output {
        Some(out_path) => {
            let file = File::create_new(&out_path)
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

    if let Some(emitter) = jsonl_emitter.as_mut() {
        let mut ev = JobEvent::new(JobEventType::StateChanged, 0, &job_id, "remote-scan");
        ev.phase = Some(phase);
        ev.storage_id = Some(summary.storage_id.clone());
        ev.done = summary.files_emitted;
        ev.unit = Some("files".to_string());
        ev.bytes_done = summary.bytes_hashed;
        let secs = (summary.elapsed_ms as f64 / 1000.0).max(0.001);
        ev.rate_bps = (summary.bytes_hashed > 0)
            .then_some((summary.bytes_hashed as f64 / secs) as u64);
        if summary.errors == 0 {
            ev.state = Some("completed".to_string());
        } else {
            ev.state = Some("failed".to_string());
            ev.error_code = Some("MANIFEST_INCOMPLETE".to_string());
            ev.message = Some(format!("manifest incomplete ({} errors)", summary.errors));
        }
        let _ = emitter.emit(ev);
    } else {
        eprintln!(
            "[wingpv-agent] done: storage={} emitted={} skipped={} bytes={:.2} MB errors={} elapsed={:.2}s",
            summary.storage_id,
            summary.files_emitted,
            summary.files_skipped_unchanged,
            summary.bytes_hashed as f64 / (1024.0 * 1024.0),
            summary.errors,
            summary.elapsed_ms as f64 / 1000.0
        );
    }
    anyhow::ensure!(summary.errors == 0, "manifest incomplete ({} errors)", summary.errors);
    Ok(())
}
