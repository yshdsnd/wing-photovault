#![forbid(unsafe_code)]

//! Import a closed source into a new catalog.
//!
//! Save details beside the destination and print a summary or JSON.
//! All progress and diagnostic messages are emitted exclusively to `stderr`.

use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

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

    /// Reuse scan data in an empty initialized database. Save a JSON report beside the destination.
    #[arg(long, required = true)]
    import: bool,

    /// Preview without changing the destination. Still save a report.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Print the JSON report instead of the Japanese summary.
    #[arg(long)]
    json: bool,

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

fn save_report(mut file: NamedTempFile, dir: &Path, report: &Value) -> io::Result<PathBuf> {
    serde_json::to_writer_pretty(&mut file, report)?;
    file.as_file().sync_all()?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for n in 0..1000 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = dir.join(format!("import-report-{stamp}{suffix}.json"));
        match file.persist_noclobber(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => file = e.file,
            Err(e) => return Err(e.error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn summary(report: &Value, elapsed: Duration, dry_run: bool) {
    let retained = |kind: &str| {
        report["retained"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == kind)
            .count()
    };
    let seconds = elapsed.as_secs();
    println!(
        "{}",
        if dry_run {
            "予行完了（新DBへの書き込みなし）"
        } else {
            "インポート完了"
        }
    );
    println!(
        "  取り込み対象（実在確認待ち）  {} 件",
        report["unconfirmed"]
    );
    println!(
        "  再スキャン対象  {} 件",
        report["rescan"].as_array().unwrap().len()
    );
    println!(
        "  未完了の操作  {} 件",
        report["pending"].as_array().unwrap().len()
    );
    println!("  ゴミ箱内のファイル  {} 件", retained("trash"));
    println!("  隔離中のファイル  {} 件", retained("quarantine"));
    println!("処理時間  {} 分 {} 秒", seconds / 60, seconds % 60);
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let start = Instant::now();
    let dir = cli
        .dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Check directory access before committing anything to the new catalog.
    let file = match NamedTempFile::new_in(dir) {
        Ok(file) => file,
        Err(e) => {
            eprintln!(
                "レポートの保存先を確認してください（{}）。処理を開始できませんでした。{e}",
                dir.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let report = match run_import(&cli) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("Import failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let saved = save_report(file, dir, &report);
    if cli.json {
        println!("{report}");
    } else {
        summary(&report, start.elapsed(), cli.dry_run);
        if let Ok(path) = &saved {
            println!("詳細レポートを保存しました。\n  {}", path.display());
        }
        if !cli.dry_run {
            println!("次に新DBを指定した設定で wingpv scan を実行してください。");
        }
    }
    if let Err(e) = saved {
        let state = if cli.dry_run {
            "予行は完了しました"
        } else {
            "新DBへの登録は完了しています。再インポートは不要です"
        };
        eprintln!(
            "{state}。詳細レポートの保存に失敗しました（{}）。{e}",
            dir.display()
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
