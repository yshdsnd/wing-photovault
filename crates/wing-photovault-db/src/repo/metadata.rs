//! D5: Original EXIF (`content_metadata`), deterministic representative selection (`chosen`),
//! user/legacy overrides (`metadata_overrides`), and migration protection (`assets.legacy_protected`).
//!
//! Design contract: `docs/development/schema-v11.md` §代表値と補正 / §D5・D6 and `docs/development/benchmarks/b2-exif.md`.

mod content;
mod overrides;
mod representative;
mod types;

pub(super) use content::upsert_content_metadata_in_tx;
pub(crate) use content::validate_extracted_metadata;
pub(crate) use representative::recompute_asset_metadata_in_tx;
pub use types::{
    CaptureOverrideValue, MetadataField, MetadataOverrideRow, MetadataValue, OffsetConflict,
    RecomputeAssetReport,
};

#[cfg(test)]
mod tests;
