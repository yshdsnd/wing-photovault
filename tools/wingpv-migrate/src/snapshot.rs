//! Read-only source fingerprinting, WAL consistency verification, and private snapshot capture.
//!
//! Guarantees that the input database and its sidecars (`-wal`, `-shm`, `-journal`) are NEVER
//! opened by SQLite directly, NEVER receive DDL or checkpoints, and remain byte-for-byte
//! identical before and after migration (or failure).

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::error::{MigrationError, MigrationErrorKind, MigrationResult, MigrationStage};
use crate::output::is_symlink_or_reparse;

/// Sidecar suffixes recognized by SQLite.
pub const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDigest {
    pub exists: bool,
    pub byte_size: Option<u64>,
    pub blake3_hex: Option<String>,
}

/// Complete before/after fingerprint of the source database and all SQLite sidecar paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceFingerprint {
    pub main_db: FileDigest,
    pub wal: FileDigest,
    pub shm: FileDigest,
    pub journal: FileDigest,
}

impl SourceFingerprint {
    pub fn total_source_bytes(&self) -> u64 {
        self.main_db.byte_size.unwrap_or(0)
            .saturating_add(self.wal.byte_size.unwrap_or(0))
            .saturating_add(self.shm.byte_size.unwrap_or(0))
            .saturating_add(self.journal.byte_size.unwrap_or(0))
    }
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

fn digest_optional_direct_file(path: &Path, stage: MigrationStage) -> MigrationResult<FileDigest> {
    let map_io = |e: io::Error| MigrationError::new(stage, MigrationErrorKind::Io(e));
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(FileDigest {
                exists: false,
                byte_size: None,
                blake3_hex: None,
            });
        }
        Err(e) => return Err(map_io(e)),
    };

    if is_symlink_or_reparse(&meta) {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "refusing symlink or reparse point '{}' as migration input/sidecar (aliases can hide uncheckpointed WAL files; pass the direct physical catalog path)",
                path.display()
            )),
        ));
    }
    if !meta.is_file() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InvalidPath(format!(
                "path '{}' exists but is not a regular file",
                path.display()
            )),
        ));
    }

    let mut file = File::open(path).map_err(map_io)?;
    let nlink = file_hardlink_count(&file).map_err(map_io)?;
    if nlink > 1 {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "refusing multi-hardlink file '{}' (nlink={nlink}): canonical SQLite sidecar (-wal/-shm/-journal) location cannot be uniquely determined",
                path.display()
            )),
        ));
    }

    // Reject Windows 8.3 short names (e.g. LONGCA~1.DB for LongCatalogName.db) or any other
    // filename alias whose canonical physical file name differs from the passed path's file name,
    // because SQLite sidecars (-wal/-shm/-journal) live beside the real long filename.
    let canonical = fs::canonicalize(path).map_err(map_io)?;
    let input_name = path.file_name();
    let canonical_name = canonical.file_name();
    if input_name != canonical_name {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "refusing non-canonical filename alias '{}' (physical name is '{}'): short names or filename aliases can hide uncheckpointed WAL files",
                path.display(),
                canonical.display()
            )),
        ));
    }

    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(map_io)?;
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
pub fn fingerprint_source(src_path: &Path, stage: MigrationStage) -> MigrationResult<SourceFingerprint> {
    let main_db = digest_optional_direct_file(src_path, stage)?;
    if !main_db.exists {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InvalidPath(format!(
                "source database does not exist: '{}'",
                src_path.display()
            )),
        ));
    }
    let wal = digest_optional_direct_file(&sidecar_path(src_path, "-wal"), stage)?;
    let shm = digest_optional_direct_file(&sidecar_path(src_path, "-shm"), stage)?;
    let journal = digest_optional_direct_file(&sidecar_path(src_path, "-journal"), stage)?;
    Ok(SourceFingerprint {
        main_db,
        wal,
        shm,
        journal,
    })
}

/// Re-verify that `src_path` and all its sidecars are byte-for-byte identical to `expected`.
pub fn verify_source_unchanged(
    src_path: &Path,
    expected: &SourceFingerprint,
    stage: MigrationStage,
) -> MigrationResult<()> {
    let current = fingerprint_source(src_path, stage)?;
    if &current != expected {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::SourceMutated(format!(
                "source database or its sidecars changed while migrating '{}' (stop all v10 writers and take a fresh consistent copy)",
                src_path.display()
            )),
        ));
    }
    Ok(())
}

/// Stream-copy `from` to `to` (creating `to` exclusively) and return total bytes written.
fn copy_file_exclusive(from: &Path, to: &Path) -> io::Result<u64> {
    let mut reader = File::open(from)?;
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        total = total.saturating_add(n as u64);
    }
    writer.sync_all()?;
    Ok(total)
}

fn read_sqlite_page_size(db_path: &Path, stage: MigrationStage) -> MigrationResult<usize> {
    let mut file = File::open(db_path)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
    let mut header = [0u8; 100];
    if let Err(e) = file.read_exact(&mut header) {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(format!(
                "source file is shorter than 100-byte SQLite header ({e})"
            )),
        ));
    }
    if &header[0..16] != b"SQLite format 3\0" {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(
                "source file does not begin with SQLite format 3 header".to_string(),
            ),
        ));
    }
    let raw = u16::from_be_bytes([header[16], header[17]]) as usize;
    let page_size = if raw == 1 { 65536 } else { raw };
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::UnsupportedSourceSchema(format!(
                "invalid SQLite page size {page_size} in header"
            )),
        ));
    }
    Ok(page_size)
}

fn wal_checksum_step(data: &[u8], big_endian: bool, mut s0: u32, mut s1: u32) -> (u32, u32) {
    debug_assert!(data.len().is_multiple_of(8));
    for chunk in data.as_chunks::<8>().0 {
        let x0 = if big_endian {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        } else {
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        };
        let x1 = if big_endian {
            u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])
        } else {
            u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]])
        };
        s0 = s0.wrapping_add(x0).wrapping_add(s1);
        s1 = s1.wrapping_add(x1).wrapping_add(s0);
    }
    (s0, s1)
}

/// Strictly validate a non-empty SQLite WAL file before checkpointing our private copy.
///
/// Fails closed on:
/// - truncated WAL header (< 32 bytes)
/// - invalid WAL magic number
/// - page size mismatch with the main DB header
/// - invalid WAL header checksum
/// - truncated trailing frame (`(len - 32) % (24 + page_size) != 0`)
/// - corrupted frame checksum within the active WAL salt generation
fn validate_wal_integrity(
    wal_path: &Path,
    expected_page_size: usize,
    stage: MigrationStage,
) -> MigrationResult<u64> {
    let mut file = File::open(wal_path)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
    let wal_len = file
        .metadata()
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?
        .len();
    if wal_len == 0 {
        return Ok(0);
    }
    if wal_len < 32 {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "WAL file is truncated ({wal_len} bytes < 32-byte WAL header)"
            )),
        ));
    }

    let mut hdr = [0u8; 32];
    file.read_exact(&mut hdr)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;

    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let big_endian = match magic {
        0x377f_0682 => false,
        0x377f_0683 => true,
        other => {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::InconsistentSnapshot(format!(
                    "WAL file has invalid magic 0x{other:08x}"
                )),
            ));
        }
    };

    let wal_page_size = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if wal_page_size != expected_page_size {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "WAL page size ({wal_page_size}) does not match main DB page size ({expected_page_size})"
            )),
        ));
    }

    let (exp_s0, exp_s1) = wal_checksum_step(&hdr[0..24], big_endian, 0, 0);
    let hdr_s0 = u32::from_be_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
    let hdr_s1 = u32::from_be_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);
    if (exp_s0, exp_s1) != (hdr_s0, hdr_s1) {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(
                "WAL header checksum mismatch (corrupted or incomplete WAL)".to_string(),
            ),
        ));
    }

    let frame_size = 24u64 + expected_page_size as u64;
    let payload_len = wal_len - 32;
    if !payload_len.is_multiple_of(frame_size) {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "WAL file has truncated trailing frame (payload={payload_len} bytes, frame_size={frame_size} bytes)"
            )),
        ));
    }

    let salt1 = &hdr[16..20];
    let salt2 = &hdr[20..24];
    let frame_count = payload_len / frame_size;
    let mut frame_hdr = [0u8; 24];
    let mut page_buf = vec![0u8; expected_page_size];
    let (mut s0, mut s1) = (exp_s0, exp_s1);
    let mut active_frames = 0u64;

    for frame_idx in 0..frame_count {
        file.read_exact(&mut frame_hdr)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;
        file.read_exact(&mut page_buf)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;

        if &frame_hdr[8..12] != salt1 || &frame_hdr[12..16] != salt2 {
            // End of active WAL generation; remaining frames belong to an older recycled WAL cycle.
            break;
        }

        (s0, s1) = wal_checksum_step(&frame_hdr[0..8], big_endian, s0, s1);
        (s0, s1) = wal_checksum_step(&page_buf, big_endian, s0, s1);

        let f_s0 = u32::from_be_bytes([frame_hdr[16], frame_hdr[17], frame_hdr[18], frame_hdr[19]]);
        let f_s1 = u32::from_be_bytes([frame_hdr[20], frame_hdr[21], frame_hdr[22], frame_hdr[23]]);
        if (s0, s1) != (f_s0, f_s1) {
            return Err(MigrationError::new(
                stage,
                MigrationErrorKind::InconsistentSnapshot(format!(
                    "WAL frame #{frame_idx} checksum mismatch (inconsistent or corrupted WAL copy)"
                )),
            ));
        }
        active_frames += 1;
    }

    Ok(active_frames)
}

/// Open a closed standalone SQLite snapshot strictly read-only with `immutable=1`.
pub(crate) fn immutable_uri(path: &Path, stage: MigrationStage) -> MigrationResult<String> {
    let raw = path.to_str().ok_or_else(|| {
        MigrationError::new(
            stage,
            MigrationErrorKind::InvalidPath(format!(
                "snapshot path is not valid UTF-8: '{}'",
                path.display()
            )),
        )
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

pub fn open_immutable_read_only(path: &Path, stage: MigrationStage) -> MigrationResult<Connection> {
    let uri = immutable_uri(path, stage)?;
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
    Ok(conn)
}

/// Private, isolated copy of the source DB (with WAL cleanly folded into the private copy
/// when the source was a dedicated copy carrying uncheckpointed WAL commits).
pub struct CapturedSnapshot {
    pub snapshot_path: PathBuf,
    pub source_fingerprint: SourceFingerprint,
    pub wal_frames_applied: u64,
}

/// Capture a consistent private snapshot of `src_path` inside `work_dir` without ever
/// opening `src_path` with SQLite or modifying any file at `src_path`.
pub fn capture_source_snapshot(
    src_path: &Path,
    work_dir: &Path,
) -> MigrationResult<CapturedSnapshot> {
    let stage = MigrationStage::SnapshotSource;

    let before = fingerprint_source(src_path, stage)?;

    // Reject unrecovered rollback journal immediately.
    if before.journal.exists {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "source database '{}' has an unrecovered '-journal' file; close/recover v10 cleanly before migrating",
                src_path.display()
            )),
        ));
    }

    // Reject orphaned -shm without -wal.
    if before.shm.exists && !before.wal.exists {
        return Err(MigrationError::new(
            stage,
            MigrationErrorKind::InconsistentSnapshot(format!(
                "source database '{}' has an orphaned '-shm' file without '-wal'",
                src_path.display()
            )),
        ));
    }

    let snap_db = work_dir.join("source_snapshot.db");
    copy_file_exclusive(src_path, &snap_db)
        .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;

    let mut wal_frames_applied = 0u64;
    if before.wal.exists {
        let src_wal = sidecar_path(src_path, "-wal");
        let snap_wal = sidecar_path(&snap_db, "-wal");
        copy_file_exclusive(&src_wal, &snap_wal)
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Io(e)))?;

        // Re-verify source immediately after copying both main DB and -wal so any concurrent
        // writer that mutated either file mid-copy is caught fail-closed.
        verify_source_unchanged(src_path, &before, stage)?;

        // Validate DB header + WAL header/frame checksums on our PRIVATE copy before opening SQLite.
        let page_size = read_sqlite_page_size(&snap_db, stage)?;
        wal_frames_applied = validate_wal_integrity(&snap_wal, page_size, stage)?;

        // Fold the validated private WAL into our private snapshot copy so downstream reads
        // see the exact latest committed state while keeping the original source untouched.
        {
            let conn = Connection::open_with_flags(
                &snap_db,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;

            let (busy, _log, _checkpointed): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
            if busy != 0 {
                return Err(MigrationError::new(
                    stage,
                    MigrationErrorKind::InconsistentSnapshot(
                        "private snapshot WAL checkpoint was busy; refusing incomplete snapshot"
                            .to_string(),
                    ),
                ));
            }
            conn.execute_batch("PRAGMA journal_mode = DELETE;")
                .map_err(|e| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
            conn.close()
                .map_err(|(_, e)| MigrationError::new(stage, MigrationErrorKind::Sqlite(e)))?;
        }

        // Remove any residual private sidecars so we can open the private copy with immutable=1.
        for ext in SQLITE_SIDECARS {
            let p = sidecar_path(&snap_db, ext);
            if p.exists() {
                let _ = fs::remove_file(&p);
            }
        }
    } else {
        // Standalone DB: re-verify source fingerprint immediately after copy.
        verify_source_unchanged(src_path, &before, stage)?;
    }

    Ok(CapturedSnapshot {
        snapshot_path: snap_db,
        source_fingerprint: before,
        wal_frames_applied,
    })
}
