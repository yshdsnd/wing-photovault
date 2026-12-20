pub(crate) mod box_transfer;
pub(crate) mod record_selector;
pub(crate) mod restore_destination;
mod box_ops;
mod list;
mod purge;
mod put;
mod report;
mod restore;

pub(crate) use box_ops::cmd_quarantine_to_trash;

use std::path::Path;

use anyhow::Result;

use box_ops::cmd_trash_to_quarantine;
use list::cmd_trash_list;
use purge::cmd_trash_purge;
use put::cmd_trash_put;
use restore::cmd_trash_restore;

use crate::cli::{OutputFormat, TrashArgs};

pub(crate) fn cmd_trash(
    config_path: &Path,
    args: &TrashArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let has_mutation = args.put
        || args.restore.is_some()
        || args.restore_all
        || args.quarantine.is_some()
        || args.quarantine_all
        || args.delete.is_some()
        || args.clean;
    if args.list && has_mutation {
        anyhow::bail!(
            "cannot combine `--list` with `--put`, `--restore`, `--restore-all`, `--quarantine`, `--quarantine-all`, `--delete`, or `--clean`"
        );
    }
    if (args.to.is_some() || args.rename_on_conflict)
        && !(args.restore.is_some() || args.restore_all)
    {
        anyhow::bail!(
            "`--to` and `--rename-on-conflict` require `--restore <SPEC>` or `--restore-all`"
        );
    }
    if args.put {
        return cmd_trash_put(config_path, args, quiet, format);
    }
    if args.restore.is_some() || args.restore_all {
        return cmd_trash_restore(
            config_path,
            args.restore.as_deref(),
            args.restore_all,
            args.to.as_deref(),
            args.rename_on_conflict,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    if args.quarantine.is_some() || args.quarantine_all {
        return cmd_trash_to_quarantine(
            config_path,
            args.quarantine.as_deref(),
            args.quarantine_all,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    if args.delete.is_some() || args.clean {
        return cmd_trash_purge(
            config_path,
            args.delete.as_deref(),
            args.clean,
            args.expired,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    cmd_trash_list(config_path, args.expired, args.limit, format)
}
