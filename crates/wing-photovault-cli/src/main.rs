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

pub(crate) use cli::*;
#[allow(unused_imports)]
pub(crate) use commands::*;
pub(crate) use common::*;
pub(crate) use trash::{cmd_quarantine_to_trash, cmd_trash};

use std::thread;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use wing_photovault_core::platform::resolve_default_config_path;
use wing_photovault_db::{DuplicateFilter, FindCursor, FindFilter, JournalFilter};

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
    let matches = cmd.get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    ui::init(cli.format, cli.no_color, cli.no_pager);
    init_logging(cli.verbose, cli.quiet);
    let config_path = resolve_default_config_path(cli.config.as_deref());

    match cli.command {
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
        } => {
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
                    quiet: cli.quiet,
                    format: cli.format,
                },
            )
        }
        Commands::Derivatives(args) => {
            cmd_derivatives(&config_path, &args, cli.quiet, cli.format)
        }
        Commands::Stats(args) => {
            let StatsArgs {
                subcommand,
                percent,
                year,
                camera,
                lens,
                no_cache,
            } = *args;
            let mut opts = StatsOpts {
                show_percent: percent,
                show_by_domain: false,
                show_by_format: false,
                show_by_camera: false,
                show_by_lens: false,
                show_all: false,
                show_by_year: false,
                show_gear_history: false,
                show_cost_per_shot: false,
                split_extenders: false,
                show_focal_dist: false,
                show_focal_35mm: false,
                year,
                camera,
                lens,
                export_timeline_svg: None,
                min_shots: 100,
                exclude_camera: Vec::new(),
                show_coverage: false,
                export_coverage_svg: None,
                coverage_by_bytes: false,
                no_cache,
                quiet: cli.quiet,
            };
            match subcommand {
                None => {}
                Some(StatsSubcommand::Storage {
                    by_domain,
                    by_format,
                    coverage,
                    coverage_metric,
                    export_svg,
                }) => {
                    let any_selected = by_domain || by_format || coverage || export_svg.is_some();
                    opts.show_by_domain = by_domain || !any_selected;
                    opts.show_by_format = by_format || !any_selected;
                    opts.show_coverage = coverage || !any_selected;
                    opts.coverage_by_bytes = matches!(coverage_metric, CoverageMetric::Bytes);
                    opts.export_coverage_svg = export_svg;
                }
                Some(StatsSubcommand::Gear {
                    history,
                    cost,
                    split_extenders,
                    export_svg,
                    min_shots,
                    exclude_camera,
                }) => {
                    opts.show_by_camera = true;
                    opts.show_by_lens = true;
                    opts.show_gear_history = history;
                    opts.show_cost_per_shot = cost;
                    opts.split_extenders = split_extenders;
                    opts.export_timeline_svg = export_svg;
                    opts.min_shots = min_shots;
                    opts.exclude_camera = exclude_camera;
                }
                Some(StatsSubcommand::Photos {
                    by_year,
                    focal,
                    focal_35mm,
                }) => {
                    let any_selected = by_year || focal || focal_35mm;
                    opts.show_by_year = by_year || !any_selected;
                    opts.show_focal_dist = focal || !any_selected;
                    opts.show_focal_35mm = focal_35mm;
                }
            }
            cmd_stats(&config_path, opts, cli.format)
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
            let FindArgs {
                target,
                ext,
                camera,
                lens,
                year,
                since,
                until,
                min_focal,
                max_focal,
                min_iso,
                max_iso,
                min_f,
                max_f,
                path,
                path_regex,
                asset_id,
                file_id,
                role,
                presence,
                unbacked,
                on_storages,
                not_on_storages,
                added_since,
                updated_since,
                limit,
                cursor,
                page_info,
                details,
                diagnose,
                full_path,
                copy_to,
                with_companions,
                flat,
                unique_names,
                name_prefix,
                dry_run,
            } = *args;
            let (resolved_storage, resolved_prefix) = resolve_storage_and_path_target(
                &config_path,
                target.as_deref(),
                None,
                None,
            )?;
            let from_date = since
                .or_else(|| year.map(|y| format!("{y:04}")))
                .map(|s| normalize_cli_date_from(&s))
                .transpose()?;
            let to_date = until
                .or_else(|| year.map(|y| format!("{y:04}")))
                .map(|s| normalize_cli_date_to(&s))
                .transpose()?;
            validate_cli_date_range(from_date.as_deref(), to_date.as_deref())?;
            let added_since_rfc = added_since
                .as_deref()
                .map(parse_since_rfc3339)
                .transpose()?;
            let updated_since_rfc = updated_since
                .as_deref()
                .map(parse_since_rfc3339)
                .transpose()?;
            let decoded_cursor = match cursor {
                Some(raw) => Some(
                    FindCursor::decode(&raw)
                        .map_err(|msg| anyhow::anyhow!("invalid --cursor: {msg}"))?,
                ),
                None => None,
            };
            cmd_find(
                &config_path,
                FindFilter {
                    storage_id: resolved_storage,
                    format: ext,
                    camera,
                    lens,
                    from_date,
                    to_date,
                    min_focal_mm: min_focal,
                    max_focal_mm: max_focal,
                    min_iso,
                    max_iso,
                    min_f_number: min_f,
                    max_f_number: max_f,
                    path_prefix: resolved_prefix,
                    path_contains: path,
                    path_regex,
                    asset_id,
                    file_id,
                    role,
                    presence: Some(presence),
                    unbacked_only: unbacked,
                    on_storages,
                    not_on_storages,
                    added_since: added_since_rfc,
                    updated_since: updated_since_rfc,
                    limit: (limit > 0).then_some(limit as i64),
                    cursor: decoded_cursor,
                },
                FindExecOpts {
                    page_info,
                    details,
                    diagnose,
                    full_path,
                    quiet: cli.quiet,
                    copy_to,
                    with_companions,
                    flat,
                    unique_names: unique_names || name_prefix.is_some(),
                    name_prefix,
                    dry_run,
                },
                cli.format,
            )
        }
        Commands::Verify {
            target,
            older_than_days,
            limit,
            cooldown_every,
            cooldown_secs,
            dry_run,
        } => {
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
            limit,
            dry_run,
        } => {
            if list && prune {
                anyhow::bail!("cannot combine `--list` and `--prune`");
            }
            let (resolved_storage, resolved_prefix) =
                resolve_storage_and_path_target(&config_path, target.as_deref(), None, None)?;
            if prune {
                cmd_prune_missing(
                    &config_path,
                    resolved_storage,
                    resolved_prefix,
                    path_contains,
                    path_regex,
                    limit.filter(|&n| n > 0),
                    limit.or(Some(50)).filter(|&n| n > 0),
                    dry_run,
                    false,
                    cli.format,
                )
            } else {
                cmd_prune_missing(
                    &config_path,
                    resolved_storage,
                    resolved_prefix,
                    path_contains,
                    path_regex,
                    None,
                    limit.or(Some(50)).filter(|&n| n > 0),
                    true,
                    true,
                    cli.format,
                )
            }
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
                cli.format,
            ),
            ManifestSubcommand::Import { input, storage } => cmd_import_manifest(
                &config_path,
                &input,
                storage.as_deref(),
                cli.quiet,
                cli.format,
            ),
        },
        Commands::Trash(args) => cmd_trash(&config_path, &args, cli.quiet, cli.format),
        Commands::Move(args) => cmd_move_dispatch(&config_path, &args, cli.quiet, cli.format),
    }
}

