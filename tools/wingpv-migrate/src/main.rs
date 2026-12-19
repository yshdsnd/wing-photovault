#![forbid(unsafe_code)]

//! `wingpv-migrate` — Standalone one-way Schema v10 -> v11 migration CLI.
//!
//! Structured output (`--format json`) is written exclusively to `stdout`.
//! All progress and diagnostic messages are emitted exclusively to `stderr`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use serde::Serialize;
use wing_photovault_migrate::{
    migrate_v10_to_v11, MigrationHooks, MigrationOptions, MigrationStage, ProgressEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Parser)]
#[command(
    name = "wingpv-migrate",
    version,
    about = "Import a closed catalog into a freshly initialized database with --import"
)]
struct Cli {
    /// Path to the closed or consistent-copy v10 SQLite catalog (never modified).
    src: PathBuf,

    /// Empty db init catalog for --import, otherwise an unused conversion output path.
    dst: PathBuf,

    /// Reuse scan data in an empty initialized database. Emits a JSON report.
    #[arg(long, conflicts_with_all = ["merge", "min_free_bytes"])]
    import: bool,

    /// Run against a private copy without publishing any changes.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Confirmed Asset merge old_id:final_id (repeat for multiple sources).
    #[arg(long, value_parser = wing_photovault_migrate::parse_merge)]
    merge: Vec<(i64, i64)>,

    /// Additional minimum free space reserve (in bytes) required on the output volume.
    #[arg(long, default_value_t = 0)]
    min_free_bytes: u64,

    /// Output format for the final report (stdout).
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Suppress progress output on stderr.
    #[arg(long)]
    no_progress: bool,
}

#[derive(Serialize)]
struct JsonErrorOutput {
    ok: bool,
    failed_stage: MigrationStage,
    error: String,
    output_published: bool,
    switch_eligible: bool,
    progress_log: Vec<ProgressEvent>,
}

fn run_import(cli: &Cli) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    use wing_photovault_migrate::import::{import_catalog, import_with_progress};
    if cli.no_progress {
        return import_catalog(&cli.src, &cli.dst, cli.dry_run);
    }
    // A single SQLite statement or source fingerprint can take minutes.
    // Channel closure stops the timer immediately on success or failure.
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<String>();
        scope.spawn(move || {
            let start = Instant::now();
            let mut current = String::new();
            loop {
                match rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(message) => current = message,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                eprintln!("{current}  (経過 {} 秒)", start.elapsed().as_secs());
            }
        });
        import_with_progress(&cli.src, &cli.dst, cli.dry_run, move |message| {
            let _ = tx.send(message);
        })
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if cli.import {
        return match run_import(&cli) {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Import failed: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let mut options = MigrationOptions::new(cli.src, cli.dst);
    options.dry_run = cli.dry_run;
    options.merges = cli.merge;
    options.min_free_bytes = cli.min_free_bytes;

    let mut hooks = MigrationHooks::default();
    if !cli.no_progress {
        hooks.progress = Some(Box::new(|ev: ProgressEvent| {
            let suffix = match (ev.rows_processed, ev.rows_total) {
                (Some(done), Some(total)) => format!(" [{done}/{total}]"),
                _ => String::new(),
            };
            eprintln!(
                "[{}/{}] {}: {}{}",
                ev.step_index,
                ev.total_steps,
                ev.stage.as_str(),
                ev.message,
                suffix
            );
        }));
    }

    match migrate_v10_to_v11(&options, &mut hooks) {
        Ok(report) => {
            match cli.format {
                OutputFormat::Json => match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(e) => {
                        eprintln!("error: failed to serialize JSON report: {e}");
                        return ExitCode::from(1);
                    }
                },
                OutputFormat::Text => {
                    println!("wingpv-migrate: OK (dry_run={})", report.dry_run);
                    println!("  source: {}", report.src_path.display());
                    println!(
                        "  output: {} (published={})",
                        report.dst_path.display(),
                        report.output_published
                    );
                    if let (Some(bytes), Some(hash)) = (&report.output_bytes, &report.output_blake3)
                    {
                        println!("  output_bytes: {bytes}");
                        println!("  output_blake3: {hash}");
                    }
                    println!("  wal_frames_applied: {}", report.wal_frames_applied);
                    println!(
                        "  switch_eligible: {} ({})",
                        report.switch_eligible, report.switch_eligibility_reason
                    );
                    for d in &report.domains {
                        println!(
                            "  domain {}: rows={}, verified={}, status={:?}",
                            d.id, d.rows_converted, d.verified, d.status
                        );
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            match cli.format {
                OutputFormat::Json => {
                    let err_text = err.kind.to_string();
                    let payload = JsonErrorOutput {
                        ok: false,
                        failed_stage: err.stage,
                        error: err_text.clone(),
                        output_published: false,
                        switch_eligible: false,
                        progress_log: err.progress_log,
                    };
                    if let Ok(json) = serde_json::to_string_pretty(&payload) {
                        println!("{json}");
                    } else {
                        eprintln!("error: {err_text}");
                    }
                }
                OutputFormat::Text => {
                    eprintln!("wingpv-migrate: FAILED at stage '{}'", err.stage.as_str());
                    eprintln!("  reason: {}", err.kind);
                    eprintln!("  output_published: false");
                    eprintln!("  switch_eligible: false");
                }
            }
            ExitCode::from(1)
        }
    }
}
