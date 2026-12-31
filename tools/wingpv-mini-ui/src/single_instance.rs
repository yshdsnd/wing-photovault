use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) enum SingleInstanceError {
    AlreadyRunning { path: PathBuf },
    Io { path: PathBuf, source: std::io::Error },
}

impl std::fmt::Display for SingleInstanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning { path } => write!(
                f,
                "WING PhotoVault Mini UI は既に起動しています（ロック: {}）。",
                path.display()
            ),
            Self::Io { path, source } => write!(
                f,
                "二重起動防止ロックの取得に失敗しました ({}): {source}",
                path.display()
            ),
        }
    }
}

/// OS-enforced exclusive single-instance lock for `wingpv-mini-ui`.
///
/// Uses a 0-byte sentinel file locked via `std::fs::File::try_lock()` (zero `unsafe`,
/// never written to, never `remove_file`'d on drop, automatically released on crash).
pub(crate) struct SingleInstanceGuard {
    _file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

impl SingleInstanceGuard {
    pub(crate) fn default_lock_path() -> PathBuf {
        #[cfg(windows)]
        {
            if let Some(local_app_data) =
                std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
            {
                return PathBuf::from(local_app_data)
                    .join("WING-PhotoVault")
                    .join("wingpv-mini-ui.lock");
            }
            std::env::temp_dir().join("wingpv-mini-ui.lock")
        }
        #[cfg(not(windows))]
        {
            if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())
            {
                return PathBuf::from(runtime_dir).join("wingpv-mini-ui.lock");
            }
            let user_raw = std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .unwrap_or_else(|_| "unknown".to_string());
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for b in user_raw.bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
            std::env::temp_dir().join(format!("wingpv-mini-ui-{hash:016x}.lock"))
        }
    }

    pub(crate) fn acquire_default() -> Result<Self, SingleInstanceError> {
        Self::acquire_at(&Self::default_lock_path())
    }

    pub(crate) fn acquire_at(path: &Path) -> Result<Self, SingleInstanceError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|source| SingleInstanceError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|source| SingleInstanceError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                path: path.to_path_buf(),
            }),
            Err(TryLockError::WouldBlock) => Err(SingleInstanceError::AlreadyRunning {
                path: path.to_path_buf(),
            }),
            Err(TryLockError::Error(source)) => Err(SingleInstanceError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests;
