use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse config file {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },

    #[error("invalid configuration: {0}")]
    ConfigInvalid(String),

    #[error("metadata extraction failed: {0}")]
    Metadata(String),

    #[error("safety lock busy for {resource} ({mode} requested): {lock_path}")]
    LockBusy {
        resource: String,
        mode: String,
        lock_path: PathBuf,
    },
}

pub type CoreResult<T> = Result<T, CoreError>;
