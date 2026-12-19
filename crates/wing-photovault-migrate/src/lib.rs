#![forbid(unsafe_code)]

//! Standalone Schema v10 -> v11 one-way migration engine (`wingpv-migrate`) and
//! reusable conversion/verification test harness (D11a / Issue #73).
//!
//! Architecture boundaries (`docs/development/adr/0012-v11-cutover.md`, `docs/development/schema-v11.md`):
//! - Product crates (`wing-photovault-core`, `wing-photovault-db`, `wing-photovault-cli`,
//!   `wing-photovault-agent`) NEVER depend on `wing-photovault-migrate`.
//! - All v10 schema reading and validation is isolated in `crate::v10`.
//! - Input databases are NEVER opened by SQLite directly and NEVER mutated.
//! - Output databases are written exclusively to an unused path via private staging + `hard_link`.
//! - Incomplete or unverified outputs are NEVER marked switch-eligible.

pub mod domains;
pub mod engine;
pub mod error;
pub mod fixtures;
pub mod output;
pub mod snapshot;
pub mod v10;

pub use domains::{default_domains, DomainReport, DomainStatus, MigrationDomain};
pub use engine::{
    migrate_v10_to_v11, migrate_with_domains, MigrationHooks, MigrationOptions, MigrationReport,
};
pub use error::{
    MigrationError, MigrationErrorKind, MigrationResult, MigrationStage, ProgressEvent, RowLocation,
};
pub use snapshot::{fingerprint_source, FileDigest, SourceFingerprint};

/// Parse a confirmed migration merge from either command.
pub fn parse_merge(s: &str) -> std::result::Result<(i64, i64), String> {
    let (a, b) = s.split_once(':').ok_or("expected old_id:target_id")?;
    Ok((
        a.parse().map_err(|_| "invalid old_id")?,
        b.parse().map_err(|_| "invalid target_id")?,
    ))
}
