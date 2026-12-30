//! Background job submission (`-b` / `--background`, `-f` / `--foreground`, and
//! `[jobs].default_background`).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §1, §4, §5.
//!
//! - Default execution mode is always Foreground.
//! - Implicit `[jobs].default_background = true` applies ONLY for interactive TTY + text output
//!   on eligible worker commands without `--dry-run` / `--export-jsonl`.
//! - Explicit `-b` / `--background` works in both TTY and non-TTY / `--format json|jsonl`,
//!   rejects `--dry-run`, `--export-jsonl`, `--job-id`, and unsupported subcommands (Fail Closed),
//!   and never injects `--yes` or implicit approval flags.
//! - Enqueues into `jobs.db` with `enqueue_job_with_limit` (`[jobs].max_queued_jobs`), wakes a
//!   running daemon over Local IPC when available, or spawns a detached standalone
//!   `wingpv --job-id <id>` worker process when no daemon is active.

#[cfg(test)]
mod tests;

use std::io::IsTerminal;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig, UiLang};
use wing_photovault_core::ipc::{
    read_bounded_line_with_timeout, write_json_line_with_timeout, DaemonRequest, DaemonResponse,
    IpcEndpoint, IpcStream, MAX_IPC_LINE_BYTES,
};
use wing_photovault_core::model::{BackupMode, StorageTier};
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};
use wing_photovault_db::{
    Database, JobPriority, JobResourceSpec, JobsDatabase, NewJobInput, ResourceKind, ResumePolicy,
};

use crate::cli::{Cli, Commands, OutputFormat};
use crate::commands::jobs::{
    canonical_catalog_path_string, resolve_jobs_db_path, QueuedJobArgs,
    QUEUED_JOB_ARGS_SCHEMA_VERSION,
};
use crate::common::{
    print_json, resolve_storage_and_path_target, resolve_storage_only_target,
};
use crate::ux;

const WAKE_RPC_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionMode {
    Foreground,
    Background,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ModeInputs {
    pub(crate) explicit_bg: bool,
    pub(crate) explicit_fg: bool,
    pub(crate) has_adopt_job_id: bool,
    pub(crate) default_background: bool,
    pub(crate) is_tty: bool,
    pub(crate) format: OutputFormat,
    pub(crate) subcommand_eligible: bool,
    pub(crate) has_dry_run: bool,
    pub(crate) has_export_jsonl: bool,
}

/// Resolve whether a command runs in foreground or background mode per ADR 0013 §1.
pub(crate) fn resolve_execution_mode(input: ModeInputs) -> Result<ExecutionMode> {
    if input.explicit_bg && input.explicit_fg {
        anyhow::bail!("--background (-b) cannot be combined with --foreground (-f)");
    }
    if input.has_adopt_job_id && input.explicit_bg {
        anyhow::bail!("--background (-b) cannot be combined with --job-id");
    }
    if input.has_adopt_job_id || input.explicit_fg {
        return Ok(ExecutionMode::Foreground);
    }
    if input.explicit_bg {
        if !input.subcommand_eligible {
            anyhow::bail!(
                "--background (-b) is only supported for worker commands: scan, verify, backup, move, import"
            );
        }
        if input.has_dry_run {
            anyhow::bail!("--background (-b) cannot be combined with --dry-run (-n)");
        }
        if input.has_export_jsonl {
            anyhow::bail!("--background (-b) cannot be combined with --export-jsonl");
        }
        return Ok(ExecutionMode::Background);
    }
    if input.default_background
        && input.is_tty
        && matches!(input.format, OutputFormat::Text)
        && input.subcommand_eligible
        && !input.has_dry_run
        && !input.has_export_jsonl
    {
        return Ok(ExecutionMode::Background);
    }
    Ok(ExecutionMode::Foreground)
}

/// Strip global CLI flags (both before and after the subcommand, stopping at `--`) while
/// preserving all worker flags and positional arguments verbatim. Never injects `--yes`.
pub(crate) fn build_worker_argv(raw_args: &[String]) -> Vec<String> {
    const VALUE_FLAGS: &[&str] = &[
        "--config",
        "-c",
        "--job-id",
        "--format",
        "--lang",
        "--mini-ui-protocol",
    ];
    const BOOL_FLAGS: &[&str] = &[
        "--background",
        "-b",
        "--foreground",
        "-f",
        "--help-expert",
        "--verbose",
        "--quiet",
        "-q",
        "--no-pager",
        "--no-color",
    ];

    let mut out = Vec::with_capacity(raw_args.len());
    let mut i = 0;
    let mut after_double_dash = false;
    while i < raw_args.len() {
        let tok = raw_args[i].as_str();
        if after_double_dash {
            out.push(raw_args[i].clone());
            i += 1;
            continue;
        }
        if tok == "--" {
            out.push(raw_args[i].clone());
            after_double_dash = true;
            i += 1;
            continue;
        }
        if BOOL_FLAGS.contains(&tok) {
            i += 1;
            continue;
        }
        if VALUE_FLAGS.contains(&tok) {
            i += 2;
            continue;
        }
        if VALUE_FLAGS
            .iter()
            .any(|f| tok.strip_prefix(f).is_some_and(|rest| rest.starts_with('=')))
            || (tok.starts_with("-c") && tok.len() > 2 && !tok.starts_with("--"))
        {
            i += 1;
            continue;
        }
        out.push(raw_args[i].clone());
        i += 1;
    }
    out
}

fn command_flags(cmd: &Commands) -> (bool, bool, bool) {
    match cmd {
        Commands::Scan { export_jsonl, .. } => (true, false, *export_jsonl),
        Commands::Verify { dry_run, .. } => (true, *dry_run, false),
        Commands::Import(args) => (true, args.dry_run, false),
        Commands::Backup(args) => (true, args.dry_run, false),
        Commands::Move(args) => (true, args.dry_run, false),
        _ => (false, false, false),
    }
}

struct BackgroundJobSpec {
    op_type: &'static str,
    priority: JobPriority,
    resume_policy: ResumePolicy,
    resources: Vec<JobResourceSpec>,
    is_card_import: bool,
}

fn build_background_spec(
    config_path: &Path,
    cfg: &Config,
    cmd: &Commands,
) -> Result<BackgroundJobSpec> {
    match cmd {
        Commands::Scan { target, .. } => {
            let resolved_storage =
                resolve_storage_only_target(config_path, target.as_deref(), None)?;
            let targets: Vec<&StorageConfig> = cfg
                .storages
                .iter()
                .filter(|s| resolved_storage.as_deref().is_none_or(|id| s.id == id))
                .collect();
            if targets.is_empty() {
                anyhow::bail!("no matching storages found in {}", config_path.display());
            }
            let mut resources = vec![JobResourceSpec {
                kind: ResourceKind::Catalog,
                id: "catalog".to_string(),
                mode: LockMode::Shared,
            }];
            for st in targets {
                resources.push(JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: st.id.clone(),
                    mode: LockMode::Exclusive,
                });
            }
            Ok(BackgroundJobSpec {
                op_type: "scan",
                priority: JobPriority::Low,
                resume_policy: ResumePolicy::Auto,
                resources,
                is_card_import: false,
            })
        }
        Commands::Verify { target, .. } => {
            let (resolved_storage, _) =
                resolve_storage_and_path_target(config_path, target.as_deref(), None, None)?;
            let targets: Vec<&StorageConfig> = cfg
                .storages
                .iter()
                .filter(|s| resolved_storage.as_deref().is_none_or(|id| s.id == id))
                .collect();
            if targets.is_empty() {
                anyhow::bail!("no matching storages configured in {}", config_path.display());
            }
            let mut resources = vec![JobResourceSpec {
                kind: ResourceKind::Catalog,
                id: "catalog".to_string(),
                mode: LockMode::Shared,
            }];
            for st in targets {
                resources.push(JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: st.id.clone(),
                    mode: LockMode::Shared,
                });
            }
            Ok(BackgroundJobSpec {
                op_type: "verify",
                priority: JobPriority::Low,
                resume_policy: ResumePolicy::Auto,
                resources,
                is_card_import: false,
            })
        }
        Commands::Import(args) => {
            if !args.source.exists() {
                anyhow::bail!(
                    "import source path does not exist: {}",
                    args.source.display()
                );
            }
            let dst_id = if let Some(explicit) = args.to.as_deref() {
                if !cfg.storages.iter().any(|s| s.id == explicit) {
                    anyhow::bail!(
                        "destination storage '{}' is not configured in {}",
                        explicit,
                        config_path.display()
                    );
                }
                explicit.to_string()
            } else {
                let auto = ux::select_default_import_target(cfg).ok_or_else(|| {
                    anyhow::anyhow!(
                        "no online writable storage found for import (specify --to <storage>)"
                    )
                })?;
                auto.id.clone()
            };
            let resources = vec![
                JobResourceSpec {
                    kind: ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: LockMode::Shared,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: dst_id,
                    mode: LockMode::Exclusive,
                },
            ];
            Ok(BackgroundJobSpec {
                op_type: "import",
                priority: JobPriority::High,
                resume_policy: ResumePolicy::Manual,
                resources,
                is_card_import: true,
            })
        }
        Commands::Backup(args) => {
            if args.restore.is_some() {
                anyhow::bail!(
                    "--background (-b) is not yet supported for `backup --restore` (only backup sync)"
                );
            }
            let (resolved_from, _) =
                resolve_storage_and_path_target(config_path, args.target.as_deref(), None, None)?;
            let dst = if let Some(explicit) = args.to.as_deref() {
                let Some(st) = cfg.storages.iter().find(|s| s.id == explicit) else {
                    anyhow::bail!(
                        "destination backup storage '{}' is not configured in {}",
                        explicit,
                        config_path.display()
                    );
                };
                if st.tier != StorageTier::Backup
                    || st.backup_mode != BackupMode::Managed
                    || !st.allows_backup_write()
                {
                    anyhow::bail!(
                        "destination storage '{}' is not a writable (non-sealed) Managed Backup",
                        explicit
                    );
                }
                st
            } else {
                let candidates: Vec<&StorageConfig> = cfg
                    .storages
                    .iter()
                    .filter(|s| {
                        s.tier == StorageTier::Backup
                            && s.backup_mode == BackupMode::Managed
                            && s.allows_backup_write()
                    })
                    .collect();
                if candidates.len() != 1 {
                    anyhow::bail!(
                        "background backup requires an explicit `--to <storage>` when {} writable Managed Backup storages are configured",
                        candidates.len()
                    );
                }
                candidates[0]
            };
            let mut resources = vec![
                JobResourceSpec {
                    kind: ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: LockMode::Shared,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: dst.id.clone(),
                    mode: LockMode::Exclusive,
                },
            ];
            if let Some(from_id) = resolved_from {
                if from_id != dst.id {
                    resources.push(JobResourceSpec {
                        kind: ResourceKind::Storage,
                        id: from_id,
                        mode: LockMode::Shared,
                    });
                }
            }
            Ok(BackgroundJobSpec {
                op_type: "backup",
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Auto,
                resources,
                is_card_import: false,
            })
        }
        Commands::Move(args) => {
            if args.list_folders {
                anyhow::bail!("--background (-b) cannot be combined with `move --list`");
            }
            if args.cascade || args.evict_backed_archive {
                anyhow::bail!(
                    "--background (-b) is not supported for `move --cascade` / `--evict-backed-archive`; specify a single explicit source and destination storage"
                );
            }
            if args.demote.is_some() {
                anyhow::bail!(
                    "--background (-b) is not supported for `move --demote`; specify an explicit source and destination storage"
                );
            }
            let Some(src_raw) = args.src_target.as_deref() else {
                anyhow::bail!(
                    "background move requires an explicit `<src_storage[:path]>` and destination storage"
                );
            };
            let (Some(src_id), _) =
                resolve_storage_and_path_target(config_path, Some(src_raw), None, None)?
            else {
                anyhow::bail!(
                    "background move requires an explicit configured source storage ID"
                );
            };
            if !cfg.storages.iter().any(|s| s.id == src_id) {
                anyhow::bail!(
                    "source storage '{}' is not configured in {}",
                    src_id,
                    config_path.display()
                );
            }
            let dst_raw = match (args.dst_storage.as_deref(), args.to.as_deref()) {
                (Some(_), Some(_)) => {
                    anyhow::bail!("specify destination either positionally or with `--to`, not both")
                }
                (Some(d), None) | (None, Some(d)) => d,
                (None, None) => {
                    anyhow::bail!(
                        "background move requires an explicit destination storage (`<DST>` or `--to <DST>`)"
                    )
                }
            };
            if !cfg.storages.iter().any(|s| s.id == dst_raw) {
                anyhow::bail!(
                    "background move requires an explicit configured destination storage ID (got '{dst_raw}')"
                );
            }
            if src_id == dst_raw {
                anyhow::bail!("source and destination storage must differ ('{src_id}')");
            }
            let resources = vec![
                JobResourceSpec {
                    kind: ResourceKind::Catalog,
                    id: "catalog".to_string(),
                    mode: LockMode::Shared,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: src_id,
                    mode: LockMode::Exclusive,
                },
                JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: dst_raw.to_string(),
                    mode: LockMode::Exclusive,
                },
            ];
            Ok(BackgroundJobSpec {
                op_type: "move",
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Manual,
                resources,
                is_card_import: false,
            })
        }
        _ => anyhow::bail!(
            "--background (-b) is only supported for worker commands: scan, verify, backup, move, import"
        ),
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BackgroundSubmitOutput {
    pub(crate) job_id: String,
    pub(crate) op_type: String,
    pub(crate) state: String,
    pub(crate) priority: String,
    pub(crate) dispatch_mode: String,
    pub(crate) worker_argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) card_removal_warning: Option<String>,
}

fn try_wake_daemon(endpoint: &IpcEndpoint) -> bool {
    let Ok(mut stream) = IpcStream::connect(endpoint) else {
        return false;
    };
    if write_json_line_with_timeout(&mut stream, &DaemonRequest::Wake, WAKE_RPC_TIMEOUT).is_err() {
        stream.assume_flushed();
        return false;
    }
    let ok = match read_bounded_line_with_timeout(&mut stream, MAX_IPC_LINE_BYTES, WAKE_RPC_TIMEOUT)
    {
        Ok(Some(line)) => serde_json::from_str::<DaemonResponse>(&line)
            .map(|r| r.ok)
            .unwrap_or(false),
        _ => false,
    };
    stream.assume_flushed();
    ok
}

fn spawn_detached_worker(config_path: &Path, job_id: &str, worker_argv: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current wingpv executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("--config")
        .arg(config_path)
        .arg("--job-id")
        .arg(job_id)
        .arg("--quiet")
        .arg("--no-pager")
        .arg("--no-color")
        .arg("--format")
        .arg("json")
        .args(worker_argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .with_context(|| format!("failed to spawn background worker for job '{job_id}'"))?;
    Ok(())
}

fn card_removal_warning_message(lang: UiLang, job_id: &str) -> String {
    match lang {
        UiLang::Ja => format!(
            "注意: バックグラウンド取り込みが完了するまで SD/CFexpress カードや外部メディアを抜かないでください。完了確認: wingpv jobs follow {job_id}"
        ),
        UiLang::En => format!(
            "WARNING: Do NOT remove the SD/CFexpress card or external media until the background import job completes. Monitor progress with: wingpv jobs follow {job_id}"
        ),
    }
}

/// Check execution mode for the parsed CLI invocation. If background execution is selected,
/// validate, enqueue into `jobs.db`, wake a running daemon or spawn a detached worker, print
/// the submission result, and return `Ok(true)`. Returns `Ok(false)` to proceed in foreground.
pub(crate) fn maybe_submit_background(
    config_path: &Path,
    cli: &Cli,
    raw_args: &[String],
    lang: UiLang,
) -> Result<bool> {
    let (subcommand_eligible, has_dry_run, has_export_jsonl) = command_flags(&cli.command);
    let has_adopt_job_id = cli.adopt_job_id.is_some();

    // Fast path: avoid loading config unless background mode might apply.
    let might_be_background =
        cli.background || (!cli.foreground && !has_adopt_job_id && subcommand_eligible);
    if !might_be_background {
        return Ok(false);
    }

    let default_background = if cli.background || cli.foreground || has_adopt_job_id {
        false
    } else {
        Config::load(config_path)
            .map(|c| c.jobs.default_background)
            .unwrap_or(false)
    };
    let is_tty = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();

    let mode = resolve_execution_mode(ModeInputs {
        explicit_bg: cli.background,
        explicit_fg: cli.foreground,
        has_adopt_job_id,
        default_background,
        is_tty,
        format: cli.format,
        subcommand_eligible,
        has_dry_run,
        has_export_jsonl,
    })?;
    if mode == ExecutionMode::Foreground {
        return Ok(false);
    }

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!(
            "catalog database does not exist: {}",
            cfg.general.db_path.display()
        );
    }
    let cat_ro = Database::open_read_only(&cfg.general.db_path)?;
    let catalog_id = cat_ro
        .catalog_id()?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "catalog '{}' has no catalog_id; run a foreground command or `wingpv init` first",
                cfg.general.db_path.display()
            )
        })?;
    drop(cat_ro);

    let spec = build_background_spec(config_path, &cfg, &cli.command)?;
    let worker_argv = build_worker_argv(raw_args);
    let args_json = serde_json::to_string(&QueuedJobArgs {
        schema_version: QUEUED_JOB_ARGS_SCHEMA_VERSION,
        argv: worker_argv.clone(),
    })?;
    QueuedJobArgs::parse_and_validate(&args_json, spec.op_type)?;

    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let jobs_db_path = resolve_jobs_db_path(&cfg);
    let jobs_db = JobsDatabase::open_or_create(&jobs_db_path).with_context(|| {
        format!(
            "failed to open job ledger database '{}'",
            jobs_db_path.display()
        )
    })?;
    let job = jobs_db.enqueue_job_with_limit(
        &NewJobInput {
            catalog_path: catalog_path.clone(),
            catalog_id: Some(catalog_id),
            host_id: cfg.host.id.clone(),
            op_type: spec.op_type.to_string(),
            op_group_id: None,
            args_json,
            priority: spec.priority,
            resume_policy: spec.resume_policy,
            resources: spec.resources,
        },
        cfg.jobs.max_queued_jobs,
    )?;

    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
    let dispatch_mode = if try_wake_daemon(&endpoint) {
        "daemon"
    } else if SafetyLockDir::for_catalog_db(&cfg.general.db_path)
        .ok()
        .and_then(|d| d.is_daemon_alive().ok())
        .unwrap_or(false)
    {
        "queued_for_daemon"
    } else {
        if let Err(err) = spawn_detached_worker(config_path, &job.job_id, &worker_argv) {
            if let Ok(expected_no) = jobs_db.latest_attempt_no(&job.job_id) {
                let _ = jobs_db.block_queued_job_if_unchanged(
                    &job.job_id,
                    expected_no,
                    &err.to_string(),
                    Some("WORKER_SPAWN_FAILED"),
                );
            }
            return Err(err);
        }
        "standalone_worker"
    };

    let card_removal_warning = spec
        .is_card_import
        .then(|| card_removal_warning_message(lang, &job.job_id));
    let output = BackgroundSubmitOutput {
        job_id: job.job_id,
        op_type: job.op_type,
        state: job.state.as_str().to_string(),
        priority: job.priority.as_str().to_string(),
        dispatch_mode: dispatch_mode.to_string(),
        worker_argv,
        card_removal_warning,
    };

    match cli.format {
        OutputFormat::Json => print_json(&output)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&output)?),
        OutputFormat::Text => match lang {
            UiLang::Ja => {
                println!(
                    "バックグラウンドジョブを登録しました: id={} op={} state={} priority={} dispatch={}",
                    output.job_id, output.op_type, output.state, output.priority, output.dispatch_mode
                );
                println!("進捗確認: wingpv jobs follow {}", output.job_id);
                if let Some(ref warn) = output.card_removal_warning {
                    println!("{warn}");
                }
            }
            UiLang::En => {
                println!(
                    "queued background job: id={} op={} state={} priority={} dispatch={}",
                    output.job_id, output.op_type, output.state, output.priority, output.dispatch_mode
                );
                println!("monitor: wingpv jobs follow {}", output.job_id);
                if let Some(ref warn) = output.card_removal_warning {
                    println!("{warn}");
                }
            }
        },
    }
    Ok(true)
}
