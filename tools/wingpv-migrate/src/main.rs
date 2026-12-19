#![forbid(unsafe_code)]

//! Import a closed source into a new catalog.
//!
//! JSON output is written exclusively to `stdout`.
//! All progress and diagnostic messages are emitted exclusively to `stderr`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "wingpv-migrate",
    version,
    about = "Import a closed catalog into a freshly initialized database with --import"
)]
struct Cli {
    /// Path to the closed v10 catalog. Its WAL is included in an automatic temporary copy.
    src: PathBuf,

    /// Empty catalog created by db init.
    dst: PathBuf,

    /// Reuse scan data in an empty initialized database. Emits a JSON report.
    #[arg(long, required = true)]
    import: bool,

    /// Run against a private copy without publishing any changes.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Suppress progress output on stderr.
    #[arg(long)]
    no_progress: bool,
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

    match run_import(&cli) {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Import failed: {e}");
            ExitCode::FAILURE
        }
    }
}
