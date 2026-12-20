//! D7: Catalog scan, import, ingest, RAW+JPEG pairing, and sidecar/companion linking.
//!
//! Design contract: `docs/development/schema-v11.md` §D7・D8, `docs/development/benchmarks/b1-asset-contents.md`,
//! `docs/development/benchmarks/b2-exif.md`, and `crates/wing-photovault-db/src/repo/scan.rs`.

mod batch;
mod ingest;
mod pairing;
mod runs;
mod relocation;

pub use batch::UpsertBatchReport;
pub use ingest::{IngestFileOutcome, IngestFileRequest};

#[cfg(test)]
mod tests;
