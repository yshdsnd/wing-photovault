//! Fingerprint closed catalogs and open the source exclusively for reading.
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::{ImportError, ImportResult};
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDigest {
    pub exists: bool,
    pub byte_size: Option<u64>,
    pub blake3_hex: Option<String>,
}

/// Complete before/after fingerprint of the source database and all SQLite sidecar paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFingerprint {
    pub main_db: FileDigest,
    pub wal: FileDigest,
    pub shm: FileDigest,
    pub journal: FileDigest,
}

pub fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_hardlink_count(file: &File) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink())
    }
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file)?;
        Ok(info.number_of_links())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(1)
    }
}

fn digest_optional_direct_file(path: &Path) -> ImportResult<FileDigest> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(FileDigest {
                exists: false,
                byte_size: None,
                blake3_hex: None,
            });
        }
        Err(e) => return Err(e.into()),
    };

    if is_symlink_or_reparse(&meta) {
        return Err(ImportError::InconsistentSnapshot(format!(
                "refusing symlink or reparse point '{}' as migration input/sidecar (aliases can hide uncheckpointed WAL files; pass the direct physical catalog path)",
                path.display()
            )));
    }
    if !meta.is_file() {
        return Err(ImportError::InvalidPath(format!(
            "path '{}' exists but is not a regular file",
            path.display()
        )));
    }

    let mut file = File::open(path)?;
    let nlink = file_hardlink_count(&file)?;
    if nlink > 1 {
        return Err(ImportError::InconsistentSnapshot(format!(
                "refusing multi-hardlink file '{}' (nlink={nlink}): canonical SQLite sidecar (-wal/-shm/-journal) location cannot be uniquely determined",
                path.display()
            )));
    }

    // Reject Windows 8.3 short names (e.g. LONGCA~1.DB for LongCatalogName.db) or any other
    // filename alias whose canonical physical file name differs from the passed path's file name,
    // because SQLite sidecars (-wal/-shm/-journal) live beside the real long filename.
    let canonical = fs::canonicalize(path)?;
    let input_name = path.file_name();
    let canonical_name = canonical.file_name();
    if input_name != canonical_name {
        return Err(ImportError::InconsistentSnapshot(format!(
                "refusing non-canonical filename alias '{}' (physical name is '{}'): short names or filename aliases can hide uncheckpointed WAL files",
                path.display(),
                canonical.display()
            )));
    }

    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok(FileDigest {
        exists: true,
        byte_size: Some(total),
        blake3_hex: Some(hasher.finalize().to_hex().to_string()),
    })
}

/// Capture an immutable BLAKE3 fingerprint of `src_path` and its `-wal`/`-shm`/`-journal` paths
/// using pure read-only file I/O (never opens SQLite on `src_path`).
///
/// Rejects symlinks, Windows reparse points, and multi-hardlink files (`nlink > 1`) so an alias
/// can never silently bypass an uncheckpointed `-wal` sitting next to the real database path.
pub fn fingerprint_source(src_path: &Path) -> ImportResult<SourceFingerprint> {
    let main_db = digest_optional_direct_file(src_path)?;
    if !main_db.exists {
        return Err(ImportError::InvalidPath(format!(
            "source database does not exist: '{}'",
            src_path.display()
        )));
    }
    let wal = digest_optional_direct_file(&sidecar_path(src_path, "-wal"))?;
    let shm = digest_optional_direct_file(&sidecar_path(src_path, "-shm"))?;
    let journal = digest_optional_direct_file(&sidecar_path(src_path, "-journal"))?;
    Ok(SourceFingerprint {
        main_db,
        wal,
        shm,
        journal,
    })
}

/// Re-verify that `src_path` and all its sidecars are byte-for-byte identical to `expected`.
pub fn verify_source_unchanged(src_path: &Path, expected: &SourceFingerprint) -> ImportResult<()> {
    let current = fingerprint_source(src_path)?;
    if &current != expected {
        return Err(ImportError::SourceMutated(format!(
                "source database or its sidecars changed while migrating '{}' (stop all v10 writers and take a fresh consistent copy)",
                src_path.display()
            )));
    }
    Ok(())
}

/// SQLite may write its shared-memory index even on a read-only WAL connection.
/// Open only private copies, rebuilding the index from the copied WAL.
pub(crate) fn copy_catalog(
    src: &Path,
    original: &SourceFingerprint,
    work: &Path,
) -> ImportResult<PathBuf> {
    fn copy_bytes(from: &Path, to: &Path) -> io::Result<()> {
        // Do not inherit a read-only attribute from the original.
        io::copy(&mut File::open(from)?, &mut File::create_new(to)?)?;
        Ok(())
    }

    let copy = work.join("source.db");
    copy_bytes(src, &copy)?;
    if original.wal.byte_size.unwrap_or(0) > 0 {
        copy_bytes(&sidecar_path(src, "-wal"), &sidecar_path(&copy, "-wal"))?;
        let db = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.execute_batch("PRAGMA trusted_schema=OFF;")?;
        let (busy, frames, flushed): (i64, i64, i64) =
            db.query_row("PRAGMA wal_checkpoint(FULL)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        if busy != 0 || frames <= 0 || flushed != frames {
            return Err(ImportError::InconsistentSnapshot(
                "旧DBのWALを一時コピーに反映できません。旧アプリを正常終了して再試行してください。"
                    .into(),
            ));
        }
        db.close().map_err(|(_, err)| err)?;
    }
    Ok(copy)
}

/// Open a closed standalone SQLite snapshot strictly read-only with `immutable=1`.
pub(crate) fn immutable_uri(path: &Path) -> ImportResult<String> {
    let raw = path.to_str().ok_or_else(|| {
        ImportError::InvalidPath(format!(
            "snapshot path is not valid UTF-8: '{}'",
            path.display()
        ))
    })?;
    #[cfg(windows)]
    let normalized = raw.strip_prefix(r"\\?\").unwrap_or(raw).replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = raw.to_string();

    let escaped = normalized
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    Ok(format!("file:{escaped}?mode=ro&immutable=1"))
}

pub fn open_immutable_read_only(path: &Path) -> ImportResult<Connection> {
    let uri = immutable_uri(path)?;
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}
