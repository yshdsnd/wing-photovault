//! Hardened SSH remote NAS local-scan execution (`wingpv manifest remote-scan`).
//!
//! Spawns `ssh` directly with argument arrays (zero local shell invocation), enforces OpenSSH
//! hardening options via `wing_photovault_core::remote_scan::build_ssh_invocation`, parses
//! structured `JobEvent` JSONL progress from `stderr`, and streams validated `ScanManifestRecord`
//! JSONL lines from `stdout` into the local catalog in bounded batches.
//!
//! - Uses separate `stdout` and `stderr` reader threads feeding a bounded `sync_channel` polled
//!   with `recv_timeout`, so `Pause` / `Cancel` and remote `JobEvent` progress remain responsive
//!   even during long HDD cooldowns or large-file hashing.
//! - Uses `ResumePolicy::Manual` (pausing stops the remote command; re-run `manifest remote-scan`
//!   to continue incrementally with `remote_state_cache` / `changed_since`).
//! - When `remote_state_cache` is configured, sends `"ACK\n"` on piped stdin only after receiving
//!   [`REMOTE_MANIFEST_EOF_SENTINEL`], flushing all batches cleanly to SQLite, and observing zero
//!   rejected records.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::warn;
use wing_photovault_core::config::Config;
use wing_photovault_core::manifest_emit::REMOTE_MANIFEST_EOF_SENTINEL;
use wing_photovault_core::metadata::apply_lens_aliases;
use wing_photovault_core::model::{
    is_sidecar_extension, FileRole, ScanManifestRecord, StorageStatus,
};
use wing_photovault_core::progress::{JobEvent, JobEventType};
use wing_photovault_core::remote_scan::{build_ssh_invocation, RemoteScanOverrides};
use wing_photovault_core::safety_lock::LockMode;
use wing_photovault_db::{
    ControlRequest, JobPriority, JobProgressUpdate, ResumePolicy, ScanRunSummary, UpsertFileInput,
};

use crate::cli::OutputFormat;
use crate::common::job_session::{JobSession, JobSessionSpec};
use crate::common::{print_json, refresh_summaries_with_spinner};

const MAX_MANIFEST_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const MAX_STDERR_DIAG_LINES: usize = 20;
const MAX_STDERR_DIAG_CHARS: usize = 512;
const STDOUT_CHANNEL_CAP: usize = 64;
const CONTROL_POLL_TIMEOUT: Duration = Duration::from_millis(200);
const WAIT_POLL_SLICE: Duration = Duration::from_millis(100);

#[derive(Debug, Serialize)]
struct RemoteScanDryRunOutput {
    storage_id: String,
    dry_run: bool,
    ssh_program: String,
    ssh_args: Vec<String>,
    remote_command: String,
}

#[derive(Debug, Serialize)]
struct RemoteScanSummary {
    storage_id: String,
    job_id: String,
    records_read: u64,
    files_added: u64,
    files_updated: u64,
    raw_jpeg_merged: u64,
    records_rejected: u64,
}

enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

enum StdoutEvent {
    Line(String),
    TooLong,
    Eof,
    IoError(io::Error),
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let n = std::io::Read::take(reader.by_ref(), limit).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_bytes && !buf.ends_with(b"\n") {
        // Drain only up to and including the next '\n' using fill_buf/consume (O(1) RAM, exact alignment).
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                break;
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = available.len();
            reader.consume(len);
        }
        return Ok(BoundedLine::TooLong);
    }
    if buf.len() > max_bytes {
        return Ok(BoundedLine::TooLong);
    }
    String::from_utf8(buf)
        .map(BoundedLine::Line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn truncate_diag(s: &str) -> String {
    if s.chars().count() <= MAX_STDERR_DIAG_CHARS {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(MAX_STDERR_DIAG_CHARS).collect();
        out.push_str("...");
        out
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_remote_scan_manifest(
    config_path: &Path,
    storage_id: &str,
    dry_run: bool,
    max_files: Option<usize>,
    changed_since: Option<&str>,
    cooldown_every: Option<usize>,
    cooldown_secs: Option<u64>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let Some(storage) = cfg.storages.iter().find(|s| s.id == storage_id) else {
        anyhow::bail!(
            "storage '{}' is not configured in {}",
            storage_id,
            config_path.display()
        );
    };
    let Some(rc) = storage.remote_scan.as_ref() else {
        anyhow::bail!(
            "storage '{}' has no `remote_scan` configuration in {}",
            storage_id,
            config_path.display()
        );
    };
    let use_cache_ack = rc.remote_state_cache.is_some();

    let overrides = RemoteScanOverrides {
        max_files,
        changed_since: changed_since.map(str::to_string),
        cooldown_every,
        cooldown_secs,
    };

    if dry_run {
        let inv = build_ssh_invocation(storage, cfg.hash.algorithm, "dry-run", &overrides)
            .map_err(|e| anyhow::anyhow!(e))?;
        let out = RemoteScanDryRunOutput {
            storage_id: storage.id.clone(),
            dry_run: true,
            ssh_program: "ssh".to_string(),
            ssh_args: inv.args,
            remote_command: inv.remote_command,
        };
        match format {
            OutputFormat::Json => print_json(&out)?,
            OutputFormat::Jsonl => println!("{}", serde_json::to_string(&out)?),
            OutputFormat::Text => {
                println!(
                    "[dry-run] remote-scan '{}' via ssh:\n  remote_command: {}",
                    out.storage_id, out.remote_command
                );
            }
        }
        return Ok(());
    }

    let op_group_id = format!("remote-scan-{}", chrono::Utc::now().timestamp_millis());
    let declared_resources = JobSessionSpec::declare_resources(
        LockMode::Shared,
        vec![(storage.id.clone(), LockMode::Exclusive)],
    );
    let args_json = serde_json::json!({
        "storage_id": storage.id,
        "max_files": max_files,
        "changed_since": changed_since,
        "cooldown_every": cooldown_every,
        "cooldown_secs": cooldown_secs,
    })
    .to_string();

    let (job_session, db) = JobSession::start(
        &cfg,
        JobSessionSpec {
            op_type: "remote-scan".to_string(),
            op_group_id: Some(op_group_id),
            args_json,
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Manual,
            catalog_lock: LockMode::Shared,
            initial_storage_locks: vec![(storage.id.clone(), LockMode::Exclusive)],
            declared_resources,
            progress_unit: "files".to_string(),
        },
    )?;
    let job_id = job_session.job_id().to_string();

    let inv = match build_ssh_invocation(storage, cfg.hash.algorithm, &job_id, &overrides) {
        Ok(i) => i,
        Err(msg) => {
            drop(db);
            job_session.finish_blocked(Some(&msg), Some("INVALID_REMOTE_CONFIG"));
            anyhow::bail!("{msg}");
        }
    };

    let mut ssh_cmd = Command::new("ssh");
    ssh_cmd.args(&inv.args);
    run_remote_scan_with_command(
        &cfg,
        storage,
        job_session,
        db,
        ssh_cmd,
        use_cache_ack,
        quiet,
        format,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_remote_scan_with_command(
    cfg: &Config,
    storage: &wing_photovault_core::config::StorageConfig,
    mut job_session: JobSession,
    db: wing_photovault_db::Database,
    mut cmd: Command,
    use_cache_ack: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let job_id = job_session.job_id().to_string();
    let mut child = match cmd
        .stdin(if use_cache_ack {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            let msg = format!("failed to spawn ssh for storage '{}': {err}", storage.id);
            drop(db);
            job_session.finish_blocked(Some(&msg), Some("SSH_SPAWN_FAILED"));
            anyhow::bail!("{msg}");
        }
    };

    let mut child_stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .context("failed to capture ssh stdout pipe")?;
    let stderr = child
        .stderr
        .take()
        .context("failed to capture ssh stderr pipe")?;

    let status = if storage.root.exists() {
        StorageStatus::Online
    } else {
        StorageStatus::Offline
    };
    db.upsert_storage(storage, &cfg.host.id, status)?;
    let run_id = db.start_scan_run(&storage.id, "remote-scan")?;
    let batch_size = cfg.performance.db_batch_size.max(1);

    let latest_progress: Arc<Mutex<Option<JobProgressUpdate>>> = Arc::new(Mutex::new(None));
    let diag_lines: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));

    let mut batch: Vec<UpsertFileInput> = Vec::with_capacity(batch_size.min(512));
    let mut line_no: u64 = 0;
    let mut total_read: u64 = 0;
    let mut total_added: u64 = 0;
    let mut total_updated: u64 = 0;
    let mut total_rejected: u64 = 0;
    let mut stopped_by_control: Option<ControlRequest> = None;
    let mut saw_eof_sentinel = false;
    let mut pairs_merged: u64 = 0;
    let mut paired_done = false;

    let drain_progress = |session: &mut JobSession| {
        if let Ok(mut slot) = latest_progress.lock() {
            if let Some(update) = slot.take() {
                session.report_progress(update);
            }
        }
    };

    let (read_res, exit_status_res): (Result<()>, io::Result<std::process::ExitStatus>) =
        thread::scope(|scope| {
        let lp_ref = Arc::clone(&latest_progress);
        let dl_ref = Arc::clone(&diag_lines);
        scope.spawn(move || {
            let mut err_reader = BufReader::new(stderr);
            loop {
                match read_bounded_line(&mut err_reader, MAX_STDERR_LINE_BYTES) {
                    Ok(BoundedLine::Eof) => break,
                    Ok(BoundedLine::TooLong) => {
                        if let Ok(mut d) = dl_ref.lock() {
                            if d.len() >= MAX_STDERR_DIAG_LINES {
                                d.pop_front();
                            }
                            d.push_back("<stderr line exceeded 64 KiB limit>".to_string());
                        }
                    }
                    Ok(BoundedLine::Line(raw)) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(ev) = JobEvent::from_json_line(trimmed) {
                            if matches!(
                                ev.event_type,
                                JobEventType::Progress | JobEventType::StateChanged
                            ) {
                                let update = JobProgressUpdate {
                                    phase: ev.phase,
                                    progress_done: ev.done,
                                    progress_total: ev.total,
                                    progress_unit: ev.unit,
                                    bytes_done: ev.bytes_done,
                                    bytes_total: ev.bytes_total,
                                    rate_bps: ev.rate_bps,
                                    eta_secs: ev.eta_secs,
                                    message: ev.message,
                                };
                                if let Ok(mut slot) = lp_ref.lock() {
                                    *slot = Some(update);
                                }
                                continue;
                            }
                        }
                        if let Ok(mut d) = dl_ref.lock() {
                            if d.len() >= MAX_STDERR_DIAG_LINES {
                                d.pop_front();
                            }
                            d.push_back(truncate_diag(trimmed));
                        }
                    }
                    Err(err) => {
                        if let Ok(mut d) = dl_ref.lock() {
                            if d.len() >= MAX_STDERR_DIAG_LINES {
                                d.pop_front();
                            }
                            d.push_back(truncate_diag(&format!("stderr read error: {err}")));
                        }
                        break;
                    }
                }
            }
        });

        let (out_tx, out_rx) = mpsc::sync_channel::<StdoutEvent>(STDOUT_CHANNEL_CAP);
        scope.spawn(move || {
            let mut out_reader = BufReader::new(stdout);
            loop {
                match read_bounded_line(&mut out_reader, MAX_MANIFEST_LINE_BYTES) {
                    Ok(BoundedLine::Eof) => {
                        let _ = out_tx.send(StdoutEvent::Eof);
                        break;
                    }
                    Ok(BoundedLine::TooLong) => {
                        if out_tx.send(StdoutEvent::TooLong).is_err() {
                            break;
                        }
                    }
                    Ok(BoundedLine::Line(line)) => {
                        if out_tx.send(StdoutEvent::Line(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = out_tx.send(StdoutEvent::IoError(err));
                        break;
                    }
                }
            }
        });

        let loop_res: Result<()> = (|| {
            loop {
                drain_progress(&mut job_session);
                let ctrl = job_session.poll_control();
                if ctrl != ControlRequest::None {
                    stopped_by_control = Some(ctrl);
                    drop(child_stdin.take());
                    let _ = child.kill();
                    break;
                }

                let ev = match out_rx.recv_timeout(CONTROL_POLL_TIMEOUT) {
                    Ok(ev) => ev,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };

                match ev {
                    StdoutEvent::Eof => break,
                    StdoutEvent::TooLong => {
                        line_no += 1;
                        warn!(line_no, "remote manifest line exceeds size limit; rejecting");
                        total_rejected += 1;
                    }
                    StdoutEvent::IoError(err) => {
                        drop(child_stdin.take());
                        let _ = child.kill();
                        return Err(err).context("failed reading remote manifest stdout stream");
                    }
                    StdoutEvent::Line(raw) => {
                        line_no += 1;
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if use_cache_ack && trimmed == REMOTE_MANIFEST_EOF_SENTINEL {
                            saw_eof_sentinel = true;
                            break;
                        }

                        let mut rec: ScanManifestRecord = match serde_json::from_str(trimmed) {
                            Ok(r) => r,
                            Err(err) => {
                                warn!(line_no, error = %err, "failed to parse remote manifest line");
                                total_rejected += 1;
                                continue;
                            }
                        };
                        if rec.storage_id != storage.id {
                            warn!(
                                line_no,
                                expected = %storage.id,
                                actual = %rec.storage_id,
                                "rejected remote manifest record with mismatched storage_id"
                            );
                            total_rejected += 1;
                            continue;
                        }
                        if let Err(reason) = rec.validate() {
                            warn!(line_no, reason = %reason, "rejected invalid remote manifest record");
                            total_rejected += 1;
                            continue;
                        }
                        if let Some(meta) = rec.metadata.as_mut() {
                            apply_lens_aliases(meta, &cfg.exif.lens_aliases);
                        }

                        let file_role = if is_sidecar_extension(&rec.ext) {
                            FileRole::Sidecar
                        } else {
                            storage.tier.default_file_role()
                        };
                        batch.push(UpsertFileInput {
                            storage_id: storage.id.clone(),
                            rel_path: rec.rel_path,
                            file_name: rec.file_name,
                            file_stem: rec.file_stem,
                            ext: rec.ext,
                            byte_size: rec.byte_size,
                            mtime_ns: rec.mtime_ns,
                            ctime_ns: rec.ctime_ns,
                            media_kind: rec.media_kind,
                            format: rec.format,
                            role: file_role,
                            hash_algo: rec.hash_algo,
                            hash_hex: rec.hash_hex,
                            partial_hash: rec.partial_hash,
                            metadata: rec.metadata,
                        });
                        total_read += 1;

                        if batch.len() >= batch_size {
                            let to_flush = std::mem::take(&mut batch);
                            let report = db.upsert_scanned_batch(&to_flush, run_id)?;
                            total_added += report.added;
                            total_updated += report.updated;
                        }
                    }
                }
            }
            Ok(())
        })();

        // Disconnect bounded stdout channel BEFORE joining threads so the reader never blocks.
        drop(out_rx);

        // If waiting for ACK, flush remaining batch AND complete RAW+JPEG / sidecar pairing
        // before sending ACK so the sender never caches an unlinked/incomplete catalog state.
        let flush_res: Result<()> = if stopped_by_control.is_none()
            && loop_res.is_ok()
            && use_cache_ack
            && saw_eof_sentinel
        {
            let pre_ack: Result<()> = (|| {
                if !batch.is_empty() {
                    let to_flush = std::mem::take(&mut batch);
                    let report = db.upsert_scanned_batch(&to_flush, run_id)?;
                    total_added += report.added;
                    total_updated += report.updated;
                }
                if total_added + total_updated > 0 {
                    let pair_rep = db.pair_raw_jpeg_assets(&storage.id)?;
                    let _ = db.link_sidecar_files(&storage.id)?;
                    pairs_merged = pair_rep.pairs_merged;
                }
                paired_done = true;
                Ok(())
            })();
            match pre_ack {
                Ok(()) => {
                    if total_rejected == 0 {
                        if let Some(mut stdin) = child_stdin.take() {
                            let _ = stdin.write_all(b"ACK\n");
                            let _ = stdin.flush();
                        }
                    } else {
                        drop(child_stdin.take());
                    }
                    Ok(())
                }
                Err(err) => {
                    drop(child_stdin.take());
                    let _ = child.kill();
                    Err(err)
                }
            }
        } else {
            drop(child_stdin.take());
            if loop_res.is_err() || stopped_by_control.is_some() {
                let _ = child.kill();
            }
            Ok(())
        };

        // Wait for child exit INSIDE thread::scope (before joining stdout/stderr reader threads)
        // so Pause/Cancel can kill a hung remote process even after EOF/ACK or when stderr stays open.
        let wait_res = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    drain_progress(&mut job_session);
                    if stopped_by_control.is_none() {
                        let ctrl = job_session.poll_control();
                        if ctrl != ControlRequest::None {
                            stopped_by_control = Some(ctrl);
                            let _ = child.kill();
                            break child.wait();
                        }
                    }
                    thread::sleep(WAIT_POLL_SLICE);
                }
                Err(err) => break Err(err),
            }
        };

        (loop_res.and(flush_res), wait_res)
    });

    drain_progress(&mut job_session);
    let exit_status = exit_status_res.context("failed polling ssh process")?;

    let diag_tail = diag_lines
        .lock()
        .map(|d| d.iter().cloned().collect::<Vec<_>>().join(" | "))
        .unwrap_or_default();

    if let Some(ctrl) = stopped_by_control {
        if !batch.is_empty() {
            let report = db.upsert_scanned_batch(&batch, run_id)?;
            total_added += report.added;
            total_updated += report.updated;
        }
        let reason = match ctrl {
            ControlRequest::Pause => format!(
                "paused by job control request; re-run `wingpv manifest remote-scan {}` to continue",
                storage.id
            ),
            ControlRequest::Cancel => "cancelled by job control request".to_string(),
            ControlRequest::None => "stopped by job control request".to_string(),
        };
        // Safety invariant: never mark unseen files missing on pause/cancel.
        let summary = ScanRunSummary {
            scan_run_id: run_id,
            storage_id: storage.id.clone(),
            mode: "remote-scan".to_string(),
            status: match ctrl {
                ControlRequest::Pause => "paused".to_string(),
                ControlRequest::Cancel => "cancelled".to_string(),
                ControlRequest::None => "failed".to_string(),
            },
            files_scanned: total_read,
            files_added: total_added,
            files_updated: total_updated,
            error_count: total_rejected,
            ..Default::default()
        };
        db.finish_scan_run(&summary, Some(&reason))?;
        drop(db);
        job_session.finish_control(ctrl, Some(&reason));
        return Ok(());
    }

    if let Err(err) = read_res {
        let msg = format!("{err:#}");
        let summary = ScanRunSummary {
            scan_run_id: run_id,
            storage_id: storage.id.clone(),
            mode: "remote-scan".to_string(),
            status: "failed".to_string(),
            files_scanned: total_read,
            files_added: total_added,
            files_updated: total_updated,
            error_count: total_rejected + 1,
            ..Default::default()
        };
        let _ = db.finish_scan_run(&summary, Some(&msg));
        drop(db);
        job_session.finish_failed(Some(&msg), Some("REMOTE_SCAN_IO_ERROR"));
        return Err(err);
    }

    if !exit_status.success() {
        let code = exit_status.code();
        let msg = if diag_tail.is_empty() {
            format!("ssh remote scan failed with exit code {code:?}")
        } else {
            format!("ssh remote scan failed with exit code {code:?}: {diag_tail}")
        };
        let summary = ScanRunSummary {
            scan_run_id: run_id,
            storage_id: storage.id.clone(),
            mode: "remote-scan".to_string(),
            status: "failed".to_string(),
            files_scanned: total_read,
            files_added: total_added,
            files_updated: total_updated,
            error_count: total_rejected + 1,
            ..Default::default()
        };
        let _ = db.finish_scan_run(&summary, Some(&msg));
        drop(db);
        if total_read == 0 && code == Some(255) {
            job_session.finish_blocked(Some(&msg), Some("SSH_CONNECTION_FAILED"));
        } else {
            job_session.finish_failed(Some(&msg), Some("REMOTE_SCAN_FAILED"));
        }
        anyhow::bail!("{msg}");
    }

    if !batch.is_empty() {
        let report = db.upsert_scanned_batch(&batch, run_id)?;
        total_added += report.added;
        total_updated += report.updated;
    }

    if !paired_done && total_added + total_updated > 0 {
        let pair_rep = db.pair_raw_jpeg_assets(&storage.id)?;
        let _ = db.link_sidecar_files(&storage.id)?;
        pairs_merged = pair_rep.pairs_merged;
    }

    let out = RemoteScanSummary {
        storage_id: storage.id.clone(),
        job_id,
        records_read: total_read,
        files_added: total_added,
        files_updated: total_updated,
        raw_jpeg_merged: pairs_merged,
        records_rejected: total_rejected,
    };

    if total_rejected > 0 {
        let msg = format!(
            "remote scan rejected {} invalid/mismatched record(s) ({} valid record(s) imported)",
            total_rejected, total_read
        );
        let run_summary = ScanRunSummary {
            scan_run_id: run_id,
            storage_id: storage.id.clone(),
            mode: "remote-scan".to_string(),
            status: "failed".to_string(),
            files_scanned: total_read,
            files_added: total_added,
            files_updated: total_updated,
            raw_jpeg_merged: pairs_merged,
            error_count: total_rejected,
            ..Default::default()
        };
        db.finish_scan_run(&run_summary, Some(&msg))?;
        if total_added + total_updated > 0 {
            refresh_summaries_with_spinner(&db, quiet);
        }
        drop(db);
        job_session.finish_failed(Some(&msg), Some("MANIFEST_REJECTED"));
        match format {
            OutputFormat::Json => print_json(&out)?,
            OutputFormat::Jsonl => println!("{}", serde_json::to_string(&out)?),
            OutputFormat::Text => {
                println!(
                    "Remote scan {}: read={} added={} updated={} paired={} rejected={}",
                    out.storage_id,
                    out.records_read,
                    out.files_added,
                    out.files_updated,
                    out.raw_jpeg_merged,
                    out.records_rejected
                );
            }
        }
        anyhow::bail!("{msg}");
    }

    let run_summary = ScanRunSummary {
        scan_run_id: run_id,
        storage_id: storage.id.clone(),
        mode: "remote-scan".to_string(),
        status: "completed".to_string(),
        files_scanned: total_read,
        files_added: total_added,
        files_updated: total_updated,
        raw_jpeg_merged: pairs_merged,
        error_count: 0,
        ..Default::default()
    };
    db.finish_scan_run(&run_summary, None)?;
    if total_added + total_updated > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }
    drop(db);
    job_session.finish_completed(Some("remote scan completed"));
    match format {
        OutputFormat::Json => print_json(&out)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&out)?),
        OutputFormat::Text => {
            println!(
                "Remote scan {}: read={} added={} updated={} paired={} rejected={}",
                out.storage_id,
                out.records_read,
                out.files_added,
                out.files_updated,
                out.raw_jpeg_merged,
                out.records_rejected
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
