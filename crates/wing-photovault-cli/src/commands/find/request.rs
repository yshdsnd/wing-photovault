use std::path::{Path, PathBuf};

use anyhow::Result;
use wing_photovault_db::{FindCursor, FindFilter};

use crate::cli::FindArgs;
use crate::common::{
    normalize_cli_date_from, normalize_cli_date_to, parse_since_rfc3339,
    resolve_storage_and_path_target, validate_cli_date_range,
};

pub(crate) struct FindExecOpts {
    pub(crate) page_info: bool,
    pub(crate) details: bool,
    pub(crate) diagnose: bool,
    pub(crate) full_path: bool,
    pub(crate) quiet: bool,
    pub(crate) copy_to: Option<PathBuf>,
    pub(crate) with_companions: bool,
    pub(crate) flat: bool,
    pub(crate) unique_names: bool,
    pub(crate) name_prefix: Option<String>,
    pub(crate) dry_run: bool,
}

pub(crate) struct FindRequest {
    pub(crate) filter: FindFilter,
    pub(crate) exec: FindExecOpts,
}

impl FindRequest {
    /// Convert parsed CLI [`FindArgs`] into a validated DB [`FindFilter`] and [`FindExecOpts`].
    pub(crate) fn from_cli_args(
        config_path: &Path,
        args: FindArgs,
        quiet: bool,
    ) -> Result<Self> {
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
        } = args;

        let (resolved_storage, resolved_prefix) =
            resolve_storage_and_path_target(config_path, target.as_deref(), None, None)?;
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

        let filter = FindFilter {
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
        };

        let exec = FindExecOpts {
            page_info,
            details,
            diagnose,
            full_path,
            quiet,
            copy_to,
            with_companions,
            flat,
            unique_names: unique_names || name_prefix.is_some(),
            name_prefix,
            dry_run,
        };

        Ok(Self { filter, exec })
    }
}

pub(super) fn validate_copy_to_presence(
    filter: &FindFilter,
    exec_opts: &FindExecOpts,
) -> Result<()> {
    if exec_opts.copy_to.is_some()
        && !matches!(
            filter
                .presence
                .as_deref()
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            None | Some("present")
        )
    {
        anyhow::bail!(
            "--copy-to requires --presence present (cannot copy missing/corrupted records)"
        );
    }
    Ok(())
}
