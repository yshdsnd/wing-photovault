#![forbid(unsafe_code)]

mod cli;
mod commands;
mod common;
mod storage_guard;
mod trash;
mod ui;
mod ux;

#[cfg(test)]
mod tests;

use std::thread;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use wing_photovault_core::platform::resolve_default_config_path;
use wing_photovault_db::{DuplicateFilter, JournalFilter};

use cli::{Cli, Commands, DbSubcommand, ManifestSubcommand};
use commands::{
    backup::cmd_backup,
    benchmark::{cmd_benchmark, cmd_benchmark_db_scale},
    conflict::cmd_conflict,
    daemon::cmd_daemon,
    db::{cmd_db_backup, cmd_db_restore, cmd_normalize_lenses, DbBackupOpts, DbRestoreOpts},
    derivatives::cmd_derivatives,
    duplicates::cmd_duplicates,
    find::{cmd_find, FindRequest},
    import::cmd_import,
    init::cmd_init,
    jobs::cmd_jobs,
    journal::{cmd_journal, cmd_recover, RecoverOpts},
    manifest::{
        cmd_emit_manifest, cmd_export_manifest, cmd_import_manifest, cmd_remote_scan_manifest,
    },
    missing::cmd_prune_missing,
    move_cmd::cmd_move_dispatch,
    quarantine::{cmd_quarantine, cmd_restore, QuarantineOpts},
    scan::{cmd_scan, ScanOpts},
    schedule::cmd_schedule,
    stats::{cmd_stats, StatsRequest},
    status::cmd_status,
    verify::{cmd_verify, VerifyOpts},
};
use common::{init_logging, resolve_storage_and_path_target, resolve_storage_only_target};
use trash::{cmd_quarantine_to_trash, cmd_trash};

fn main() -> Result<()> {
    // Windows default main-thread stack is 1 MiB, which can overflow in unoptimized debug builds
    // when clap constructs large subcommand trees. Run on an explicit 8 MiB stack across platforms.
    let handle = thread::Builder::new()
        .name("wingpv-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_main)
        .context("failed to spawn main worker thread")?;
    match handle.join() {
        Ok(res) => res,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn run_main() -> Result<()> {
    let boot = ux::bootstrap_cli_help();
    let mut cmd = ux::localize_cli_command(Cli::command(), boot.lang, boot.help_expert);
    if boot.help_expert {
        print!("{}", cmd.render_long_help());
        return Ok(());
    }
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let matches = cmd.get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    common::job_session::set_mini_ui_emit_job_id(cli.mini_ui_protocol.as_deref() == Some("2"));
    if let Some(ref job_id) = cli.adopt_job_id {
        let trimmed = job_id.trim();
        if trimmed.is_empty() {
            anyhow::bail!("--job-id must not be empty");
        }
        let allowed = matches!(
            cli.command,
            Commands::Scan { .. }
                | Commands::Verify { .. }
                | Commands::Backup(_)
                | Commands::Move(_)
                | Commands::Import(_)
        );
        if !allowed {
            anyhow::bail!(
                "--job-id is only supported for worker commands (scan, verify, backup, move, import)"
            );
        }
        let worker_argv = extract_worker_argv(&raw_args);
        common::job_session::set_adopted_job(trimmed.to_string(), Some(worker_argv));
    }
    ui::init(cli.format, cli.no_color, cli.no_pager);
    init_logging(cli.verbose, cli.quiet);
    let config_path = resolve_default_config_path(cli.config.as_deref());
    if commands::background::maybe_submit_background(&config_path, &cli, boot.lang)? {
        return Ok(());
    }

    let res: Result<()> = match cli.command {
        Commands::Setup => ux::cmd_setup(&config_path),
        Commands::Check { details, no_cache } => {
            ux::cmd_check(&config_path, details, no_cache, cli.quiet, boot.lang, cli.format)
        }
        Commands::Import(args) => cmd_import(&config_path, &args, cli.quiet, cli.format),
        Commands::Backup(args) => cmd_backup(&config_path, &args, cli.quiet, cli.format),
        Commands::Scan {
            target,
            full,
            export_jsonl,
            cooldown_every,
            cooldown_secs,
            max_files,
            max_duration,
            ac_power_only,
        } => {
            let max_duration = max_duration
                .as_deref()
                .map(wing_photovault_core::platform::parse_duration_spec)
                .transpose()
                .map_err(|e| anyhow::anyhow!("invalid --max-duration: {e}"))?;
            let resolved_storage = resolve_storage_only_target(
                &config_path,
                target.as_deref(),
                None,
            )?;
            cmd_scan(
                &config_path,
                ScanOpts {
                    storage_filter: resolved_storage.as_deref(),
                    full,
                    export_jsonl,
                    cooldown_every,
                    cooldown_secs,
                    max_files,
                    max_duration,
                    ac_power_only,
                    quiet: cli.quiet,
                    format: cli.format,
                },
            )
        }
        Commands::Derivatives(args) => {
            cmd_derivatives(&config_path, &args, cli.quiet, cli.format)
        }
        Commands::Stats(args) => {
            cmd_stats(&config_path, StatsRequest::from_cli_args(*args, cli.quiet), cli.format)
        }
        Commands::Duplicates {
            target,
            path,
            path_regex,
            list,
            quarantine,
            quarantine_dir,
            include_backups,
            include_sidecars,
            min_bytes,
            limit,
            dry_run,
        } => {
            if list && quarantine {
                anyhow::bail!("cannot combine `--list` and `--quarantine`");
            }
            let (resolved_storage, resolved_prefix) = resolve_storage_and_path_target(
                &config_path,
                target.as_deref(),
                None,
                None,
            )?;
            if quarantine {
                cmd_quarantine(
                    &config_path,
                    QuarantineOpts {
                        list_only: false,
                        duplicates: true,
                        to_dir: quarantine_dir.as_deref(),
                        storage_id: resolved_storage,
                        path_prefix: resolved_prefix,
                        path_contains: path,
                        path_regex,
                        min_bytes,
                        limit: (limit > 0).then_some(limit),
                        dry_run,
                    },
                    cli.quiet,
                    cli.format,
                )
            } else {
                cmd_duplicates(
                    &config_path,
                    DuplicateFilter {
                        storage_id: resolved_storage,
                        path_prefix: resolved_prefix,
                        path_contains: path,
                        path_regex,
                        include_backups,
                        include_sidecars,
                        min_bytes,
                        limit: (limit > 0).then_some(limit),
                    },
                    cli.quiet,
                    cli.format,
                )
            }
        }
        Commands::Find(args) => {
            let req = FindRequest::from_cli_args(&config_path, *args, cli.quiet)?;
            cmd_find(&config_path, req.filter, req.exec, cli.format)
        }
        Commands::Verify {
            target,
            older_than_days,
            limit,
            cooldown_every,
            cooldown_secs,
            max_duration,
            ac_power_only,
            dry_run,
        } => {
            let max_duration = max_duration
                .as_deref()
                .map(wing_photovault_core::platform::parse_duration_spec)
                .transpose()
                .map_err(|e| anyhow::anyhow!("invalid --max-duration: {e}"))?;
            let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
                &config_path,
                target.as_deref(),
                None,
                None,
            )?;
            cmd_verify(
                &config_path,
                VerifyOpts {
                    storage_filter: resolved_storage.as_deref(),
                    path_prefix: resolved_path.as_deref(),
                    older_than_days,
                    limit: (limit > 0).then_some(limit),
                    cooldown_every,
                    cooldown_secs,
                    max_duration,
                    ac_power_only,
                    dry_run,
                    quiet: cli.quiet,
                },
                cli.format,
            )
        }
        Commands::Journal {
            target,
            list,
            op_type,
            state,
            incomplete,
            recover,
            resolve_failed,
            ack_ids,
            ignore_ids,
            reason,
            cleanup_tmp,
            min_age_mins,
            limit,
            dry_run,
        } => {
            let is_recover_action = recover
                || resolve_failed
                || !ack_ids.is_empty()
                || !ignore_ids.is_empty()
                || cleanup_tmp;
            if list && is_recover_action {
                anyhow::bail!(
                    "cannot combine `--list` with `--recover` / `--resolve-failed` / `--ack` / `--ignore` / `--cleanup-tmp`"
                );
            }
            if is_recover_action {
                if op_type.is_some() || state.is_some() || incomplete {
                    anyhow::bail!(
                        "cannot combine list filters (`--op` / `--state` / `--incomplete`) with mutating journal actions (`--recover` / `--resolve-failed` / `--ack` / `--ignore` / `--cleanup-tmp`); Fail Closed"
                    );
                }
                let resolved_storage =
                    resolve_storage_only_target(&config_path, target.as_deref(), None)?;
                cmd_recover(
                    &config_path,
                    RecoverOpts {
                        reconcile_incomplete: recover,
                        cleanup_tmp,
                        storage_filter: resolved_storage.as_deref(),
                        min_age_mins,
                        limit: limit.filter(|&n| n > 0),
                        resolve_failed,
                        ack_ids: &ack_ids,
                        ignore_ids: &ignore_ids,
                        reason: reason.as_deref(),
                        dry_run,
                    },
                    cli.quiet,
                    cli.format,
                )
            } else {
                cmd_journal(
                    &config_path,
                    JournalFilter {
                        op_type,
                        state,
                        incomplete_only: incomplete,
                        limit: limit.or(Some(50)).filter(|&n| n > 0),
                    },
                    cli.format,
                )
            }
        }
        Commands::Quarantine {
            list,
            restore,
            restore_all,
            trash,
            trash_all,
            to,
            rename_on_conflict,
            allow_last_copy,
            yes,
            limit,
            dry_run,
        } => {
            let has_action =
                restore.is_some() || restore_all || trash.is_some() || trash_all;
            if list && has_action {
                anyhow::bail!(
                    "cannot combine `--list` with `--restore`, `--restore-all`, `--trash`, or `--trash-all`"
                );
            }
            if (to.is_some() || rename_on_conflict) && !(restore.is_some() || restore_all) {
                anyhow::bail!(
                    "`--to` and `--rename-on-conflict` require `--restore <SPEC>` or `--restore-all`"
                );
            }
            if restore.is_some() || restore_all {
                cmd_restore(
                    &config_path,
                    restore.as_deref(),
                    restore_all,
                    to.as_deref(),
                    rename_on_conflict,
                    dry_run,
                    yes,
                    cli.format,
                )
            } else if trash.is_some() || trash_all {
                cmd_quarantine_to_trash(
                    &config_path,
                    trash.as_deref(),
                    trash_all,
                    allow_last_copy,
                    dry_run,
                    yes,
                    cli.quiet,
                    cli.format,
                )
            } else {
                cmd_quarantine(
                    &config_path,
                    QuarantineOpts {
                        list_only: true,
                        duplicates: false,
                        to_dir: None,
                        storage_id: None,
                        path_prefix: None,
                        path_contains: None,
                        path_regex: None,
                        min_bytes: 0,
                        limit: (limit > 0).then_some(limit),
                        dry_run: false,
                    },
                    cli.quiet,
                    cli.format,
                )
            }
        }
        Commands::Benchmark {
            path,
            limit,
            with_exiftool,
            db_scale,
        } => {
            if let Some(n) = db_scale {
                cmd_benchmark_db_scale(n, cli.format)
            } else if let Some(target) = path {
                cmd_benchmark(&config_path, &target, limit, with_exiftool, cli.format)
            } else {
                anyhow::bail!(
                    "benchmark requires either a target directory <PATH> or --db-scale <N>"
                );
            }
        }
        Commands::Missing {
            target,
            path_contains,
            path_regex,
            list,
            prune,
            include_unverified,
            status,
            limit,
            dry_run,
        } => {
            if list && prune {
                anyhow::bail!("cannot combine `--list` and `--prune`");
            }
            let (resolved_storage, resolved_prefix) =
                resolve_storage_and_path_target(&config_path, target.as_deref(), None, None)?;
            cmd_prune_missing(
                &config_path,
                wing_photovault_db::PruneMissingFilter {
                    storage_id: resolved_storage,
                    path_prefix: resolved_prefix,
                    path_contains,
                    path_regex,
                    statuses: status,
                    include_unverified,
                    max_delete: limit.filter(|&n| prune && n > 0),
                    sample_limit: limit.or(Some(50)).filter(|&n| n > 0),
                },
                dry_run || !prune,
                !prune,
                cli.format,
            )
        }
        Commands::Conflict(args) => cmd_conflict(&config_path, &args, cli.quiet, cli.format),
        Commands::Db(args) => match args.subcommand {
            DbSubcommand::Init { write_config } => {
                cmd_init(&config_path, write_config, cli.format)
            }
            DbSubcommand::Status => cmd_status(&config_path, cli.quiet, cli.format),
            DbSubcommand::Backup(b) => cmd_db_backup(
                &config_path,
                DbBackupOpts {
                    output: b.output.as_deref(),
                    keep: b.keep,
                    mirror: b.mirror,
                    mirror_storage: b.mirror_storage.as_deref(),
                    dry_run: b.dry_run,
                },
                cli.format,
            ),
            DbSubcommand::Restore(r) => cmd_db_restore(
                &config_path,
                DbRestoreOpts {
                    backup_db: &r.backup_db,
                    to_db: r.to.as_deref(),
                    config_from: r.config_from.as_deref(),
                    dry_run: r.dry_run,
                },
                cli.format,
            ),
            DbSubcommand::NormalizeLenses { dry_run } => {
                cmd_normalize_lenses(&config_path, dry_run, cli.format)
            }
        },
        Commands::Manifest(args) => match args.subcommand {
            ManifestSubcommand::Export {
                storage_pos,
                output_pos,
                storage,
                output,
            } => {
                let resolved_storage = storage_pos.or(storage).ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing storage ID: use `wingpv manifest export <STORAGE_ID> [OUT_JSONL]` or `--storage <ID>`"
                    )
                })?;
                let resolved_output = output_pos.or(output);
                cmd_export_manifest(
                    &config_path,
                    &resolved_storage,
                    resolved_output.as_deref(),
                    cli.format,
                )
            }
            ManifestSubcommand::Emit {
                source,
                storage,
                output,
                hash,
                native_exif,
                cooldown_every,
                cooldown_secs,
                max_files,
                state_cache,
                changed_since,
                exclude,
                wait_cache_ack,
            } => cmd_emit_manifest(
                &config_path,
                &source,
                &storage,
                output.as_deref(),
                hash.as_deref(),
                native_exif,
                cooldown_every,
                cooldown_secs,
                max_files,
                state_cache,
                changed_since.as_deref(),
                exclude,
                wait_cache_ack,
                cli.format,
            ),
            ManifestSubcommand::Import { input, storage } => cmd_import_manifest(
                &config_path,
                &input,
                storage.as_deref(),
                cli.quiet,
                cli.format,
            ),
            ManifestSubcommand::RemoteScan {
                storage,
                dry_run,
                max_files,
                changed_since,
                cooldown_every,
                cooldown_secs,
            } => cmd_remote_scan_manifest(
                &config_path,
                &storage,
                dry_run,
                max_files,
                changed_since.as_deref(),
                cooldown_every,
                cooldown_secs,
                cli.quiet,
                cli.format,
            ),
        },
        Commands::Trash(args) => cmd_trash(&config_path, &args, cli.quiet, cli.format),
        Commands::Move(args) => cmd_move_dispatch(&config_path, &args, cli.quiet, cli.format),
        Commands::Jobs(args) => cmd_jobs(&config_path, &args, cli.format),
        Commands::Daemon(args) => cmd_daemon(&config_path, &args, cli.format),
        Commands::Schedule(args) => cmd_schedule(&config_path, &args, cli.format),
    };
    if let Err(ref err) = res {
        common::job_session::block_unadopted_job_on_error(&config_path, err);
    }
    res
}

/// Extract the worker subcommand and its arguments by skipping known global flags appearing
/// before the subcommand token.
fn extract_worker_argv(raw_args: &[String]) -> Vec<String> {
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
    let mut i = 0;
    while i < raw_args.len() {
        let tok = raw_args[i].as_str();
        if tok == "--" {
            return raw_args[i + 1..].to_vec();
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
        return raw_args[i..].to_vec();
    }
    Vec::new()
}

