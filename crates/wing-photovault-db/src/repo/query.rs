//! D6: Catalog search (`find` / `find_page`), standard summaries (`status` / `coverage` / `stats`),
//! generation-checked `summary_cache` (direct `i64` UTC nanosecond writes, no temp triggers),
//! and Asset curation updates (`set_asset_hot_pinned`, rating, pick_status, favorite).
//!
//! Design contract: `docs/development/schema-v11.md` §D5・D6, `crates/wing-photovault-db/src/repo/workloads.rs` (B10-5).

mod cache;
mod coverage;
mod curation;
mod find;
mod summaries;

#[cfg(test)]
mod tests;
