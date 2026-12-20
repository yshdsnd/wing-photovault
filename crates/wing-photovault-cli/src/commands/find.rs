mod copy_to;
mod enrich;
mod render;
mod request;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use wing_photovault_db::{Database, FindCursor, FindFilter, FindPage};

use crate::cli::OutputFormat;
use crate::common::{catalog, load_config_or_default};
use crate::ui;

pub(crate) use copy_to::run_verified_copy_to;
pub(crate) use request::{FindExecOpts, FindRequest};

fn advance_cursor_page(
    db: &Database,
    filter: &mut FindFilter,
    next_cursor: &str,
    storage_roots: &HashMap<&str, &Path>,
    camera_crop_factors: &HashMap<String, f64>,
) -> Result<Option<FindPage>> {
    let Ok(decoded) = FindCursor::decode(next_cursor) else {
        return Ok(None);
    };
    filter.cursor = Some(decoded);
    let mut page = db.find_page(filter)?;
    enrich::enrich_find_rows(&mut page.items, storage_roots, camera_crop_factors);
    Ok(Some(page))
}

pub(crate) fn cmd_find(
    config_path: &Path,
    filter: FindFilter,
    exec_opts: FindExecOpts,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    request::validate_copy_to_presence(&filter, &exec_opts)?;

    let db = catalog::preview(&cfg)?;
    let storage_roots = enrich::build_storage_roots(&cfg);

    let mut filter = filter;
    let mut page = db.find_page(&filter)?;
    enrich::enrich_find_rows(&mut page.items, &storage_roots, &cfg.stats.camera_crop_factors);

    if let Some(dest_dir) = exec_opts.copy_to.as_deref() {
        return run_verified_copy_to(
            &cfg,
            &db,
            &page.items,
            dest_dir,
            exec_opts.with_companions,
            exec_opts.flat,
            exec_opts.unique_names,
            exec_opts.name_prefix.as_deref(),
            exec_opts.dry_run,
            format,
        );
    }

    let mut pager = ui::Pager::new();
    let mut shown_total = 0usize;

    loop {
        if exec_opts.details || exec_opts.diagnose {
            let detailed_items = enrich::build_detail_items(
                &db,
                page.items,
                &storage_roots,
                exec_opts.diagnose,
                exec_opts.quiet,
                format,
            )?;

            match format {
                OutputFormat::Json => {
                    render::emit_page_json(
                        &detailed_items,
                        page.has_more,
                        page.next_cursor.as_deref(),
                        exec_opts.page_info,
                    )?;
                    return Ok(());
                }
                OutputFormat::Jsonl => {
                    render::emit_page_jsonl(&detailed_items, page.next_cursor.as_deref())?;
                    return Ok(());
                }
                OutputFormat::Text => {
                    if !render::render_detail_items_text(
                        &mut pager,
                        &detailed_items,
                        &mut shown_total,
                    )? {
                        return Ok(());
                    }
                    if page.has_more {
                        if let Some(next) = &page.next_cursor {
                            if pager.is_enabled() {
                                if pager.prompt_next_cursor_page(shown_total)? {
                                    if let Some(next_page) = advance_cursor_page(
                                        &db,
                                        &mut filter,
                                        next,
                                        &storage_roots,
                                        &cfg.stats.camera_crop_factors,
                                    )? {
                                        page = next_page;
                                        continue;
                                    }
                                }
                            } else {
                                pager.line(ui::dim(&format!(
                                    "... more results available; pass `--cursor {next}`"
                                )))?;
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }

        match format {
            OutputFormat::Json => {
                render::emit_page_json(
                    &page.items,
                    page.has_more,
                    page.next_cursor.as_deref(),
                    exec_opts.page_info,
                )?;
                return Ok(());
            }
            OutputFormat::Jsonl => {
                render::emit_page_jsonl(&page.items, page.next_cursor.as_deref())?;
                return Ok(());
            }
            OutputFormat::Text => {
                if !render::render_summary_rows_text(
                    &mut pager,
                    &page.items,
                    exec_opts.full_path,
                    &mut shown_total,
                )? {
                    return Ok(());
                }
                if let Some(next) = &page.next_cursor {
                    if pager.is_enabled() {
                        if pager.prompt_next_cursor_page(shown_total)? {
                            if let Some(next_page) = advance_cursor_page(
                                &db,
                                &mut filter,
                                next,
                                &storage_roots,
                                &cfg.stats.camera_crop_factors,
                            )? {
                                page = next_page;
                                continue;
                            }
                        }
                        return Ok(());
                    }
                    eprintln!("Found {} file(s). Next page: --cursor {next}", page.items.len());
                } else {
                    eprintln!("Found {} file(s).", shown_total);
                }
                return Ok(());
            }
        }
    }
}
