#![forbid(unsafe_code)]
//! Import scan hints from a closed source into an initialized, empty catalog.
pub mod import;
mod snapshot;
pub mod v10;

type ImportResult<T> = Result<T, ImportError>;

#[derive(Debug, thiserror::Error)]
enum ImportError {
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("inconsistent snapshot: {0}")]
    InconsistentSnapshot(String),
    #[error("source changed: {0}")]
    SourceMutated(String),
    #[error("unsupported source schema: {0}")]
    UnsupportedSourceSchema(String),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
