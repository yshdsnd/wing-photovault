//! Schema v11 database lifecycle: explicit initialization and strict generation guard.
//!
//! Product connections validate the catalog before dispatching any command.

pub mod assets;
pub mod cutover;
pub mod journal;
pub mod metadata;
pub mod query;
pub mod recover;
pub mod retention;
pub mod scan;
pub mod schema;
pub mod storage;
pub mod time;
pub mod transfer;

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags};

use crate::error::{DbError, DbResult};
use crate::repo::{configure_connection, register_regexp_function};

pub use assets::{
    AssetRedirectRow, CreateAssetInput, MembershipChangeReport, MergeAssetReport, ResolvedAsset,
    UnlinkContentReport, V11AssetRow,
};
pub use journal::{JournalConsistencyReport, JournalPendingRow};
pub use metadata::{
    CaptureOverrideValue, MetadataField, MetadataOverrideRow, MetadataValue, OffsetConflict,
    RecomputeAssetReport,
};
pub use recover::{
    EntityObservation, JournalReferenceMismatch, MigrationReadinessReport, OwnedTmpCandidate,
    RecoverAction, RecoverEntryReport, RecoverReport, RecoverRequest, RetainedArtifact,
};
pub use retention::{
    ActiveRetentionRow, DeleteRetainedOutcome, DeleteRetainedRequest, PutToRetentionOutcome,
    PutToRetentionRequest, QuarantineToTrashOutcome, QuarantineToTrashRequest,
    RestoreConflictChoice, RestoreConflictReason, RestoreRetainedOutcome, RestoreRetainedRequest,
    RetentionEntityStatus, RetentionHistoryRow, RetentionKind, RetentionObservation,
    RetentionObservationReport, RetentionOutcome,
};
pub use scan::{IngestFileOutcome, IngestFileRequest, UpsertBatchReport};
pub use schema::{SCHEMA_V11_SQL, V11_MIGRATION_NAME, V11_SCHEMA_VERSION};
pub use storage::{
    authorize_storage_operation, execute_fs_probe, IdentityMatchState, IdentityRequirement,
    LegacyLocationRow, MountAssessment, ProbeContext, ProbeObservation, ProbeRecordOutcome,
    ProbeState, StorageMountRow, V11StorageConfigRow, V11StoragePolicy,
};
pub use time::{
    extract_matching_exif_offset, format_offset_minutes, format_utc_ns,
    is_valid_capture_timestamp, now_utc_ns, parse_exif_offset_minutes,
    parse_optional_v10_management_timestamp, parse_rfc3339_utc_input,
    parse_strict_v10_management_timestamp, validate_capture_subsec, validate_offset_minutes,
    CaptureTimestamp, TimeFieldLocation, OFFSET_MINUTES_MAX, OFFSET_MINUTES_MIN,
};
pub use transfer::{
    V11BackupCandidateRow, V11BackupFileOutcome, V11BackupFileRequest, V11MoveFileOutcome,
    V11MoveFileRequest, V11VerifyAnomaly, V11VerifyCandidateRow, V11VerifyReport,
    V11VerifyStorageRequest,
};
use schema::{read_and_validate_catalog_generation, validate_v11_schema};

/// Exclusive Schema v11 database handle.
///
/// Unlike legacy v10 `Database::open`, creation (`create_new`) and opening an existing
/// catalog (`open` / `open_read_only`) are strictly separated.
pub struct V11Database {
    pub(crate) conn: Connection,
}

impl V11Database {
    /// Explicitly initialize a brand-new Schema v11 database at an unused `path`.
    ///
    /// Fails closed if `path` already exists (including an existing 0-byte empty file)
    /// or if orphaned `-wal`/`-shm`/`-journal` sidecars exist for `path`.
    ///
    /// Initializes inside an exclusively created private staging file in the same directory,
    /// checkpoints and closes it, and publishes exclusively via `hard_link` so `path` is never
    /// partially written or blindly deleted on error. Cleanup of the staging file verifies
    /// file identity before removing it and reports any preservation/removal failure.
    pub fn create_new(path: &Path) -> DbResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        if path.try_exists()? {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("v11 database path already exists: '{}'", path.display()),
            )));
        }
        if has_any_sidecar(path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing to initialize v11 database at '{}': SQLite sidecar (-wal/-shm/-journal) already exists",
                path.display()
            )));
        }

        let (tmp_path, tmp_identity) = create_exclusive_staging_file(path)?;

        let init_res = (|| -> DbResult<()> {
            let conn = Connection::open_with_flags(
                &tmp_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            configure_connection(&conn)?;
            conn.execute_batch(SCHEMA_V11_SQL)?;
            validate_v11_schema(&conn)?;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })();

        if let Err(err) = init_res {
            return Err(attach_cleanup_report(
                err,
                cleanup_owned_staging_file(&tmp_path, &tmp_identity),
            ));
        }

        // Publish atomically and exclusively to `path`; fails with AlreadyExists if `path`
        // appeared concurrently, without touching `path`.
        if let Err(link_err) = fs::hard_link(&tmp_path, path) {
            let cleanup = cleanup_owned_staging_file(&tmp_path, &tmp_identity);
            if cleanup.is_ok() {
                return Err(link_err.into());
            }
            return Err(attach_cleanup_report(link_err.into(), cleanup));
        }

        // Remove our owned staging link (destination `path` now holds the initialized DB).
        if let Err(cleanup_msg) = cleanup_owned_staging_file(&tmp_path, &tmp_identity) {
            return Err(DbError::InvalidInput(format!(
                "v11 database initialized at '{}', but staging cleanup could not complete: {cleanup_msg}",
                path.display()
            )));
        }

        Self::open(path)
    }

    /// Create an in-memory Schema v11 database for unit tests.
    pub fn create_in_memory() -> DbResult<Self> {
        let conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        conn.execute_batch(SCHEMA_V11_SQL)?;
        validate_v11_schema(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Strictly validate a closed standalone database candidate in read-only mode
    /// (`immutable=1`) without mutating any bytes or creating/expanding sidecar files.
    ///
    /// Rejects any database with `-wal`, `-shm`, or `-journal` sidecars before calling
    /// SQLite because opening a sidecar-bearing DB cannot guarantee zero mutation of `-shm`.
    /// Use `open_read_only()` / `open()` for live catalogs with an active WAL session.
    pub fn validate_candidate(path: &Path) -> DbResult<()> {
        let _conn = open_strict_standalone_validated_conn(path)?;
        Ok(())
    }

    /// Open an existing Schema v11 database in read-write mode.
    ///
    /// Never creates a missing file and never auto-initializes an empty or broken file.
    /// Validates the schema read-only before opening RW (using `immutable=1` for standalone
    /// files and strict WAL/SHM consistency checks for active WAL sessions), and re-validates
    /// on the opened file handle before applying any connection PRAGMA (`journal_mode = WAL`, etc.).
    pub fn open(path: &Path) -> DbResult<Self> {
        cutover::require_write_permission(path, &open_validated_read_only_conn(path)?)?;

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // Re-validate on the opened handle before mutating any connection PRAGMAs
        // to defend against file replacement between preflight and open.
        validate_v11_schema(&conn)?;
        cutover::require_write_permission(path, &conn)?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Open an existing Schema v11 database in live read-only mode (`PRAGMA query_only = ON`).
    ///
    /// Performs a read-only preflight check first so rejected standalone databases (v10,
    /// 1001..=1003, empty, corrupt, schema mismatch) and invalid/truncated WAL+SHM pairs
    /// are rejected before SQLite can mutate or create sidecars.
    ///
    /// Unlike `open_snapshot_read_only`, this connection does NOT set `immutable=1`, so
    /// subsequent commits from concurrent `V11Database::open()` writers become visible on
    /// the next read transaction.
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        let _ = open_validated_read_only_conn(path)?;

        let conn = open_ro_query_only(path)?;
        // Re-validate on the opened handle to defend against file replacement after preflight.
        validate_v11_schema(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Reuse the validated handle for a single preview. A closed WAL catalog
    /// must not acquire new -wal/-shm files simply because it was previewed.
    pub(crate) fn open_preview(path: &Path) -> DbResult<Self> {
        let conn = open_validated_read_only_conn(path)?;
        if !cutover::require_permission(path, &conn, false)? {
            return Self::open_snapshot_read_only(path);
        }
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Product reads must honor the selector even when no write is requested.
    pub(crate) fn open_product_read_only(path: &Path) -> DbResult<Self> {
        let live = cutover::require_permission(path, &open_validated_read_only_conn(path)?, false)?;
        let db = if live {
            let conn = open_ro_query_only(path)?;
            validate_v11_schema(&conn)?;
            register_regexp_function(&conn)?;
            Self { conn }
        } else {
            Self::open_snapshot_read_only(path)?
        };
        if live != cutover::require_permission(path, &db.conn, false)? {
            return Err(DbError::InvalidInput("cutover changed during open".into()));
        }
        Ok(db)
    }

    /// Open a closed, standalone Schema v11 snapshot strictly read-only with `immutable=1`.
    ///
    /// Use this ONLY when the target file is guaranteed to have no concurrent writers
    /// (e.g. a closed backup snapshot or dedicated copy). Guarantees zero `-wal`/`-shm`
    /// creation both while open and after closing; rejects files that have active or
    /// unrecovered sidecars.
    pub fn open_snapshot_read_only(path: &Path) -> DbResult<Self> {
        let conn = open_strict_standalone_validated_conn(path)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn })
    }

    /// Return the schema version (`11`).
    pub fn schema_version(&self) -> DbResult<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// Return the current `catalog_generation` from `catalog_meta` (strictly validated `>= 1`).
    pub fn catalog_generation(&self) -> DbResult<i64> {
        read_and_validate_catalog_generation(&self.conn)
    }

    /// Run SQLite `PRAGMA integrity_check` and return any reported issues (empty = healthy).
    pub fn integrity_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut issues = Vec::new();
        for row in rows {
            let msg = row?;
            if !msg.eq_ignore_ascii_case("ok") {
                issues.push(msg);
            }
        }
        Ok(issues)
    }

    /// Run SQLite `PRAGMA foreign_key_check` and return any violations (empty = healthy).
    pub fn foreign_key_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let mut rows = stmt.query([])?;
        let mut violations = Vec::new();
        while let Some(row) = rows.next()? {
            let table: String = row.get(0)?;
            let rowid: Option<i64> = row.get(1)?;
            let parent: String = row.get(2)?;
            let fkid: i64 = row.get(3)?;
            violations.push(format!(
                "table={table} rowid={rowid:?} parent={parent} fkid={fkid}"
            ));
        }
        Ok(violations)
    }

    /// Internal connection accessor for D3〜D10 repository modules.
    #[allow(dead_code)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Internal mutable connection accessor for D3〜D10 repository modules.
    #[allow(dead_code)]
    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

fn ensure_existing_regular_file(path: &Path) -> DbResult<()> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(DbError::InvalidInput(format!(
            "database path '{}' is not a regular file",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(DbError::InvalidInput(format!(
            "v11 database does not exist: '{}' (use explicit v11 initialization to create a new catalog)",
            path.display()
        ))),
        Err(e) => Err(e.into()),
    }
}

fn has_any_sidecar(path: &Path) -> DbResult<bool> {
    for ext in ["-wal", "-shm", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ext);
        if Path::new(&side).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume_serial_number: u64,
    #[cfg(windows)]
    file_index: u64,
    #[cfg(not(any(unix, windows)))]
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    /// Capture OS-level physical file identity from an already-open regular `File` handle
    /// (`(dev, ino)` on Unix; `(volume_serial_number, file_index)` via
    /// `GetFileInformationByHandle` on Windows). Never relies solely on creation timestamps.
    pub(crate) fn from_file(file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(windows)]
        {
            let info = winapi_util::file::information(file).ok()?;
            Some(Self {
                volume_serial_number: info.volume_serial_number(),
                file_index: info.file_index(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            meta.created().ok().map(|created| Self {
                created: Some(created),
            })
        }
    }

    /// Inspect `path` without following symlinks or Windows reparse points, and return its
    /// OS-level physical `FileIdentity` if it is a regular file.
    pub(crate) fn from_regular_non_reparse_path(path: &Path) -> std::io::Result<Option<Self>> {
        let meta = fs::symlink_metadata(path)?;
        if storage::is_symlink_or_reparse(&meta) || !meta.is_file() {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }))
        }
        #[cfg(windows)]
        {
            let file = File::open(path)?;
            Ok(Self::from_file(&file))
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(meta.created().ok().map(|created| Self {
                created: Some(created),
            }))
        }
    }
}

fn create_exclusive_staging_file(target_path: &Path) -> DbResult<(PathBuf, Option<FileIdentity>)> {
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base_name = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("catalog.db");
    let pid = std::process::id();
    let nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0);

    for attempt in 0u32..16 {
        let candidate = parent.join(format!(
            ".{base_name}.wingpv-v11-init-{pid}-{nanos}-{attempt}.tmp"
        ));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => {
                let id = FileIdentity::from_file(&file);
                return Ok((candidate, id));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(DbError::InvalidInput(format!(
        "failed to allocate unique staging file for '{}'",
        target_path.display()
    )))
}

fn cleanup_owned_staging_file(
    staging_path: &Path,
    expected_identity: &Option<FileIdentity>,
) -> Result<(), String> {
    let Some(expected) = expected_identity else {
        return Err(format!(
            "cannot verify ownership of staging file '{}'; preserved for safety",
            staging_path.display()
        ));
    };
    let actual = match FileIdentity::from_regular_non_reparse_path(staging_path) {
        Ok(id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "failed to stat staging file '{}': {e}; preserved for safety",
                staging_path.display()
            ));
        }
    };
    if actual.as_ref() != Some(expected) {
        return Err(format!(
            "staging file '{}' identity changed; refusing to delete and preserving file",
            staging_path.display()
        ));
    }

    let mut errors = Vec::new();
    if let Err(e) = fs::remove_file(staging_path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            errors.push(format!("{}: {e}", staging_path.display()));
        }
    }
    for ext in ["-wal", "-shm", "-journal"] {
        let mut side = staging_path.as_os_str().to_owned();
        side.push(ext);
        let side_path = Path::new(&side);
        if let Err(e) = fs::remove_file(side_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                errors.push(format!("{}: {e}", side_path.display()));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("failed to remove staging file(s): {}", errors.join("; ")))
    }
}

fn attach_cleanup_report(err: DbError, cleanup: Result<(), String>) -> DbError {
    match cleanup {
        Ok(()) => err,
        Err(msg) => DbError::InvalidInput(format!("{err} (staging cleanup: {msg})")),
    }
}

enum SidecarState {
    Standalone,
    ActiveWal,
    Unrecovered(String),
}

fn inspect_sidecars(path: &Path) -> DbResult<SidecarState> {
    let wal_path = sidecar_path(path, "-wal");
    let shm_path = sidecar_path(path, "-shm");
    let journal_path = sidecar_path(path, "-journal");

    let wal = wal_path.try_exists()?;
    let shm = shm_path.try_exists()?;
    let journal = journal_path.try_exists()?;

    match (wal, shm, journal) {
        (false, false, false) => Ok(SidecarState::Standalone),
        (true, true, false) => match is_valid_active_wal_pair(&wal_path, &shm_path)? {
            Ok(()) => Ok(SidecarState::ActiveWal),
            Err(reason) => Ok(SidecarState::Unrecovered(reason)),
        },
        (true, false, false) => Ok(SidecarState::Unrecovered(
            "orphaned '-wal' file exists without '-shm' (opening would require WAL recovery and create '-shm')".to_string(),
        )),
        (false, true, false) => Ok(SidecarState::Unrecovered(
            "orphaned '-shm' file exists without '-wal'".to_string(),
        )),
        (_, _, true) => Ok(SidecarState::Unrecovered(
            "unrecovered '-journal' rollback journal exists".to_string(),
        )),
    }
}

fn sidecar_path(path: &Path, ext: &str) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(ext);
    PathBuf::from(side)
}

/// Verify that an existing `-wal` + `-shm` pair actually represents an initialized,
/// length-consistent active WAL session rather than empty, uninitialized, or truncated
/// files that would cause SQLite to run WAL-index recovery or ignore truncated frames.
fn is_valid_active_wal_pair(wal_path: &Path, shm_path: &Path) -> DbResult<Result<(), String>> {
    let shm_len = fs::metadata(shm_path)?.len();
    if shm_len < 32_768 {
        return Ok(Err(format!(
            "'-shm' file is uninitialized ({shm_len} bytes < 32768); opening would trigger WAL-index recovery and mutate '-shm'"
        )));
    }
    let mut shm_hdr = [0u8; 96];
    {
        let mut f = fs::File::open(shm_path)?;
        f.read_exact(&mut shm_hdr)?;
    }
    let copy1 = &shm_hdr[0..48];
    let copy2 = &shm_hdr[48..96];
    let version = u32::from_ne_bytes([copy1[0], copy1[1], copy1[2], copy1[3]]);
    let is_init = copy1[12];
    let sz_page_raw = u16::from_ne_bytes([copy1[14], copy1[15]]);
    let shm_page_size: u64 = if sz_page_raw == 1 {
        65_536
    } else {
        u64::from(sz_page_raw)
    };
    let mx_frame = u32::from_ne_bytes([copy1[16], copy1[17], copy1[18], copy1[19]]);
    let shm_salt = &copy1[32..40];

    if copy1 != copy2 || version != 3_007_000 || is_init != 1 {
        return Ok(Err(
            "'-shm' WAL-index header is not initialized/consistent; opening would trigger WAL-index recovery and mutate '-shm'"
                .to_string(),
        ));
    }

    let wal_len = fs::metadata(wal_path)?.len();
    if wal_len == 0 {
        if mx_frame != 0 {
            return Ok(Err(
                "'-wal' is 0 bytes while '-shm' reports committed frames; refusing unrecovered WAL state"
                    .to_string(),
            ));
        }
        // SQLite leaves `szPage = 0` in `-shm` when `mxFrame == 0` (no WAL frames written yet).
        if shm_page_size != 0
            && (!(512..=65_536).contains(&shm_page_size) || !shm_page_size.is_power_of_two())
        {
            return Ok(Err(format!(
                "'-shm' WAL-index reports invalid page size {shm_page_size}"
            )));
        }
        return Ok(Ok(()));
    }
    if !(512..=65_536).contains(&shm_page_size) || !shm_page_size.is_power_of_two() {
        return Ok(Err(format!(
            "'-shm' WAL-index reports invalid page size {shm_page_size}"
        )));
    }
    if wal_len < 32 {
        return Ok(Err(format!(
            "'-wal' file is truncated ({wal_len} bytes < 32); refusing unrecovered WAL state"
        )));
    }

    let mut wal_hdr = [0u8; 32];
    {
        let mut f = fs::File::open(wal_path)?;
        f.read_exact(&mut wal_hdr)?;
    }
    let wal_magic = &wal_hdr[0..4];
    if wal_magic != [0x37, 0x7F, 0x06, 0x82] && wal_magic != [0x37, 0x7F, 0x06, 0x83] {
        return Ok(Err(
            "'-wal' file has invalid WAL header magic; refusing unrecovered WAL state".to_string(),
        ));
    }
    let wal_format = u32::from_be_bytes([wal_hdr[4], wal_hdr[5], wal_hdr[6], wal_hdr[7]]);
    if wal_format != 3_007_000 {
        return Ok(Err(format!(
            "'-wal' file has unsupported format version {wal_format}"
        )));
    }
    let wal_page_raw = u32::from_be_bytes([wal_hdr[8], wal_hdr[9], wal_hdr[10], wal_hdr[11]]);
    let wal_page_size: u64 = if wal_page_raw == 1 {
        65_536
    } else {
        u64::from(wal_page_raw)
    };
    if wal_page_size != shm_page_size {
        return Ok(Err(format!(
            "'-wal' page size ({wal_page_size}) does not match '-shm' page size ({shm_page_size})"
        )));
    }

    if mx_frame > 0 {
        if &wal_hdr[16..24] != shm_salt {
            return Ok(Err(
                "'-wal' header salt does not match '-shm' WAL-index salt; refusing inconsistent WAL state"
                    .to_string(),
            ));
        }
        let Some(min_wal_len) = 24u64
            .checked_add(shm_page_size)
            .and_then(|frame_size| u64::from(mx_frame).checked_mul(frame_size))
            .and_then(|frames_bytes| 32u64.checked_add(frames_bytes))
        else {
            return Ok(Err(
                "overflow computing required '-wal' minimum size from '-shm' mxFrame".to_string(),
            ));
        };
        if wal_len < min_wal_len {
            return Ok(Err(format!(
                "'-wal' file is truncated ({wal_len} bytes < required {min_wal_len} bytes for mxFrame={mx_frame}, page_size={shm_page_size})"
            )));
        }
    }
    Ok(Ok(()))
}

fn open_strict_standalone_validated_conn(path: &Path) -> DbResult<Connection> {
    ensure_existing_regular_file(path)?;
    match inspect_sidecars(path)? {
        SidecarState::Standalone => {}
        SidecarState::ActiveWal => {
            return Err(DbError::InvalidInput(format!(
                "cannot inspect '{}' strictly without side-effects while SQLite WAL sidecars (-wal/-shm) exist; close writers and validate a closed standalone snapshot, or use open_read_only() for live catalogs",
                path.display()
            )));
        }
        SidecarState::Unrecovered(reason) => {
            return Err(DbError::InvalidInput(format!(
                "cannot inspect database '{}' read-only without side-effects: {reason}",
                path.display()
            )));
        }
    }
    let conn = open_standalone_immutable_conn(path)?;
    validate_v11_schema(&conn)?;
    Ok(conn)
}

fn is_sqlite_wal_header(path: &Path) -> DbResult<bool> {
    let mut f = fs::File::open(path)?;
    let mut header = [0u8; 20];
    let n = f.read(&mut header)?;
    Ok(n >= 20 && &header[..16] == b"SQLite format 3\0" && (header[18] == 2 || header[19] == 2))
}

fn open_standalone_immutable_conn(path: &Path) -> DbResult<Connection> {
    if let Some(path_str) = path.to_str() {
        #[cfg(windows)]
        let norm = path_str
            .strip_prefix(r"\\?\")
            .unwrap_or(path_str)
            .replace('\\', "/");
        #[cfg(not(windows))]
        let norm = path_str.to_string();
        let escaped = norm
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        let conn = Connection::open_with_flags(
            format!("file:{escaped}?mode=ro&immutable=1"),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA query_only = ON;")?;
        Ok(conn)
    } else if is_sqlite_wal_header(path)? {
        Err(DbError::InvalidInput(format!(
            "cannot inspect non-UTF-8 WAL database '{}' read-only without creating sidecars",
            path.display()
        )))
    } else {
        open_ro_query_only(path)
    }
}

/// Open an existing SQLite file strictly read-only and validate it as Schema v11 without
/// mutating input bytes or creating/expanding `-wal`/`-shm`/`-journal` sidecar files.
///
/// - Standalone files (no sidecars) are inspected with `immutable=1`, guaranteeing zero sidecars.
/// - Active WAL sessions (initialized `-shm` >= 32 KiB with valid header + valid `-wal`) are
///   inspected read-only with `query_only=ON` so committed WAL frames are never ignored.
/// - Unrecovered/partial/uninitialized sidecars are rejected BEFORE calling SQLite.
fn open_validated_read_only_conn(path: &Path) -> DbResult<Connection> {
    ensure_existing_regular_file(path)?;

    let ro_conn = match inspect_sidecars(path)? {
        SidecarState::Standalone => open_standalone_immutable_conn(path)?,
        SidecarState::ActiveWal => open_ro_query_only(path)?,
        SidecarState::Unrecovered(reason) => {
            return Err(DbError::InvalidInput(format!(
                "cannot inspect database '{}' read-only without side-effects: {reason}",
                path.display()
            )));
        }
    };

    validate_v11_schema(&ro_conn)?;
    Ok(ro_conn)
}

fn open_ro_query_only(path: &Path) -> DbResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::Database;
    use tempfile::tempdir;

    fn checkpoint_and_close_v11(db: V11Database) {
        db.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(db);
    }

    fn make_standalone_v11(path: &Path) {
        let db = V11Database::create_new(path).unwrap();
        checkpoint_and_close_v11(db);
        assert!(
            !has_any_sidecar(path).unwrap(),
            "expected standalone v11 fixture: {}",
            path.display()
        );
    }

    fn mutate_v11_fixture(path: &Path, sql: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(sql).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);
        assert!(!has_any_sidecar(path).unwrap());
    }

    fn assert_v11_rejected_and_immutable(path: &Path, expected_substr: &str) {
        assert!(!has_any_sidecar(path).unwrap());
        let bytes_before = fs::read(path).unwrap();

        for (label, res) in [
            ("validate_candidate", V11Database::validate_candidate(path)),
            ("open", V11Database::open(path).map(|_| ())),
            (
                "open_read_only",
                V11Database::open_read_only(path).map(|_| ()),
            ),
        ] {
            match res {
                Err(DbError::UnsupportedSchema(msg)) => {
                    assert!(
                        msg.contains(expected_substr),
                        "{label} error '{msg}' did not contain '{expected_substr}' for {}",
                        path.display()
                    );
                }
                Ok(()) => panic!("{label} unexpectedly succeeded for {}", path.display()),
                Err(other) => {
                    panic!("{label} returned unexpected error for {}: {other}", path.display())
                }
            }
            assert!(
                !has_any_sidecar(path).unwrap(),
                "{label} created sidecar file(s) for {}",
                path.display()
            );
            assert_eq!(
                fs::read(path).unwrap(),
                bytes_before,
                "{label} mutated bytes of {}",
                path.display()
            );
        }
    }

    #[test]
    fn v11_create_new_reopen_rw_ro_and_validate_candidate_succeed() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("wing-photovault-v11.db");

        // Non-existent path must fail open/open_read_only/validate_candidate and never create a file.
        assert!(V11Database::open(&db_path).is_err());
        assert!(V11Database::open_read_only(&db_path).is_err());
        assert!(V11Database::validate_candidate(&db_path).is_err());
        assert!(!db_path.exists());

        // Explicit creation initializes canonical v11 with FK enabled and 22 tables.
        {
            let db = V11Database::create_new(&db_path).unwrap();
            assert_eq!(db.schema_version().unwrap(), V11_SCHEMA_VERSION);
            assert_eq!(db.catalog_generation().unwrap(), 1);
            assert!(db.integrity_check().unwrap().is_empty());
            assert!(db.foreign_key_check().unwrap().is_empty());
            let fk_on: i64 = db
                .conn()
                .pragma_query_value(None, "foreign_keys", |r| r.get(0))
                .unwrap();
            assert_eq!(fk_on, 1);
            let table_count: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND LOWER(name) NOT GLOB 'sqlite_*'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(table_count, 22);
            checkpoint_and_close_v11(db);
        }

        // Reconnect in validate_candidate, RO, and RW modes.
        V11Database::validate_candidate(&db_path).unwrap();
        {
            let ro = V11Database::open_read_only(&db_path).unwrap();
            assert_eq!(ro.schema_version().unwrap(), V11_SCHEMA_VERSION);
            assert_eq!(ro.catalog_generation().unwrap(), 1);
        }
        {
            let rw = V11Database::open(&db_path).unwrap();
            assert_eq!(rw.schema_version().unwrap(), V11_SCHEMA_VERSION);
            let fk_on: i64 = rw
                .conn()
                .pragma_query_value(None, "foreign_keys", |r| r.get(0))
                .unwrap();
            assert_eq!(fk_on, 1);
            checkpoint_and_close_v11(rw);
        }

        // create_new must refuse overwriting an existing v11 DB and leave bytes untouched.
        let bytes_before = fs::read(&db_path).unwrap();
        assert!(matches!(
            V11Database::create_new(&db_path),
            Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&db_path).unwrap(), bytes_before);

        // create_new must refuse an existing 0-byte empty file and leave it empty.
        let empty_path = dir.path().join("existing-empty.db");
        fs::write(&empty_path, b"").unwrap();
        assert!(matches!(
            V11Database::create_new(&empty_path),
            Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert!(fs::read(&empty_path).unwrap().is_empty());

        // create_new must refuse when an orphaned -wal sidecar exists.
        let orphan_path = dir.path().join("orphan.db");
        fs::write(dir.path().join("orphan.db-wal"), b"stale").unwrap();
        assert!(matches!(
            V11Database::create_new(&orphan_path),
            Err(DbError::InvalidInput(_))
        ));
        assert!(!orphan_path.exists());

        // In-memory creation also works.
        let mem = V11Database::create_in_memory().unwrap();
        assert_eq!(mem.schema_version().unwrap(), V11_SCHEMA_VERSION);
    }

    #[test]
    fn d0_v10_opener_rejects_v11_db_without_mutating_input() {
        let dir = tempdir().unwrap();
        let v11_path = dir.path().join("canonical-v11.db");
        make_standalone_v11(&v11_path);
        let bytes_before = fs::read(&v11_path).unwrap();

        assert!(matches!(
            Database::open(&v11_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema v11")
        ));
        assert!(!has_any_sidecar(&v11_path).unwrap());
        assert_eq!(fs::read(&v11_path).unwrap(), bytes_before);

        assert!(matches!(
            Database::open_read_only(&v11_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema v11")
        ));
        assert!(!has_any_sidecar(&v11_path).unwrap());
        assert_eq!(fs::read(&v11_path).unwrap(), bytes_before);
    }

    #[test]
    fn v11_rejects_v10_with_migration_guidance_and_keeps_input_immutable() {
        let dir = tempdir().unwrap();
        let v10_wal = dir.path().join("v10-wal.db");
        let v10_snap = dir.path().join("v10-snapshot.db");
        {
            let db = Database::open(&v10_wal).unwrap();
            db.backup_to_snapshot(&v10_snap).unwrap();
        }
        // Checkpoint and close v10_wal to make it a closed standalone WAL file.
        {
            let conn = Connection::open(&v10_wal).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        for p in [&v10_wal, &v10_snap] {
            assert_v11_rejected_and_immutable(p, "wingpv-migrate");
            let before = std::fs::read(p).unwrap();
            for result in [
                crate::Database::open(p).map(drop),
                crate::Database::open_read_only(p).map(drop),
                crate::Database::validate_restore_source(p),
            ] {
                assert!(result.unwrap_err().to_string().contains("wingpv-migrate"));
                assert_eq!(std::fs::read(p).unwrap(), before);
            }
            // Also verify the error mentions v10.
            let msg = V11Database::validate_candidate(p).unwrap_err().to_string();
            assert!(msg.contains("schema v10"), "unexpected v10 message: {msg}");
        }
    }

    #[test]
    fn v11_rejects_empty_corrupt_1003_unknown_and_inconsistent_dbs_immutably() {
        let dir = tempdir().unwrap();

        // 1. Existing 0-byte empty file must never be auto-initialized.
        let empty = dir.path().join("empty.db");
        fs::write(&empty, b"").unwrap();
        assert_v11_rejected_and_immutable(&empty, "empty or uninitialized");

        // 2. Corrupted / non-SQLite file fails closed without mutating or creating sidecars.
        let corrupt = dir.path().join("corrupt.db");
        let garbage = b"not a valid sqlite database file at all";
        fs::write(&corrupt, garbage).unwrap();
        assert!(V11Database::validate_candidate(&corrupt).is_err());
        assert!(V11Database::open(&corrupt).is_err());
        assert!(V11Database::open_read_only(&corrupt).is_err());
        assert_eq!(fs::read(&corrupt).unwrap(), garbage);
        assert!(!has_any_sidecar(&corrupt).unwrap());

        // 3. Prototype 1001..=1003 (DELETE & closed WAL) and unknown user_version.
        for wal_mode in [false, true] {
            let mode = if wal_mode { "wal" } else { "del" };
            for uv in [1001, 1002, 1003] {
                let p = dir.path().join(format!("proto_{uv}_{mode}.db"));
                let conn = Connection::open(&p).unwrap();
                conn.execute_batch(if wal_mode {
                    "PRAGMA journal_mode = WAL;"
                } else {
                    "PRAGMA journal_mode = DELETE;"
                })
                .unwrap();
                conn.execute_batch(&format!(
                    "CREATE TABLE storage_config(storage_key INTEGER PRIMARY KEY, id TEXT NOT NULL);
                     PRAGMA user_version = {uv};"
                ))
                .unwrap();
                if wal_mode {
                    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                        .unwrap();
                }
                drop(conn);
                assert_v11_rejected_and_immutable(&p, &format!("user_version={uv}"));
            }
        }
        for uv in [9, 10, 12, 99, -1] {
            let p = dir.path().join(format!("unknown_{uv}.db"));
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(&format!("CREATE TABLE t(x INTEGER); PRAGMA user_version = {uv};"))
                .unwrap();
            drop(conn);
            assert_v11_rejected_and_immutable(&p, &format!("user_version={uv}"));
        }

        // 4. Conflicting 3 generation indicators.
        let cases_indicators: &[(&str, &str, &str)] = &[
            (
                "empty_migrations",
                "DELETE FROM schema_migrations;",
                "schema_migrations: table is empty",
            ),
            (
                "multi_migrations",
                "INSERT INTO schema_migrations VALUES (10, 'v10', 0);",
                "expected a single (11, 'v11_initial') row",
            ),
            (
                "wrong_migration_name",
                "UPDATE schema_migrations SET name = 'v11_other';",
                "inconsistent schema_migrations row",
            ),
            (
                "missing_meta_version",
                "DELETE FROM catalog_meta WHERE key = 'schema_version';",
                "missing required catalog_meta entry 'schema_version'",
            ),
            (
                "wrong_meta_version",
                "UPDATE catalog_meta SET value = '10' WHERE key = 'schema_version';",
                "inconsistent catalog_meta schema_version",
            ),
            (
                "uv_zero_with_v11_tables",
                "PRAGMA user_version = 0;",
                "user_version=0 is not a v11 catalog",
            ),
        ];
        for (name, sql, expected) in cases_indicators {
            let p = dir.path().join(format!("ind_{name}.db"));
            make_standalone_v11(&p);
            mutate_v11_fixture(&p, sql);
            assert_v11_rejected_and_immutable(&p, expected);
        }

        // 5. Structural DDL / PRAGMA mismatches against docs/development/schema-v11.sql.
        let cases_structural: &[(&str, &str, &str)] = &[
            (
                "missing_table",
                "DROP TABLE journal_pending;",
                "missing required v11 table 'journal_pending'",
            ),
            (
                "extra_table",
                "CREATE TABLE rogue_table(id INTEGER PRIMARY KEY) STRICT;",
                "unexpected table 'rogue_table'",
            ),
            (
                "extra_view",
                "CREATE VIEW v_proto AS SELECT 1 AS x;",
                "unexpected view(s)",
            ),
            (
                "missing_index",
                "DROP INDEX journal_open;",
                "missing required v11 index 'journal_open'",
            ),
            (
                "extra_index",
                "CREATE INDEX idx_rogue ON hosts(name);",
                "unexpected index 'idx_rogue'",
            ),
            (
                "missing_trigger",
                "DROP TRIGGER keep_alias;",
                "missing required v11 trigger 'keep_alias'",
            ),
            (
                "non_strict_table",
                "DROP TABLE legacy_location;
                 CREATE TABLE legacy_location (
                     storage_key INTEGER PRIMARY KEY REFERENCES storage_config(storage_key),
                     root_path TEXT NOT NULL, status TEXT NOT NULL, last_seen_at INTEGER
                 );",
                "table DDL/constraint mismatch in v11 table 'legacy_location'",
            ),
        ];
        for (name, sql, expected) in cases_structural {
            let p = dir.path().join(format!("ddl_{name}.db"));
            make_standalone_v11(&p);
            mutate_v11_fixture(&p, sql);
            assert_v11_rejected_and_immutable(&p, expected);
        }
    }

    #[test]
    fn v11_respects_active_wal_for_valid_and_invalid_committed_state() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("active-wal-v11.db");
        make_standalone_v11(&db_path);

        // Hold a reader open so subsequent writes stay in -wal without checkpointing.
        let writer = Connection::open(&db_path).unwrap();
        let reader = Connection::open(&db_path).unwrap();
        let rtx = reader.unchecked_transaction().unwrap();
        let _: i64 = rtx
            .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
            .unwrap();

        // 1. Valid commit in WAL -> live `open_read_only` succeeds and sees the committed row,
        //    while strict zero-mutation `validate_candidate` refuses sidecar-bearing files.
        writer
            .execute(
                "INSERT INTO hosts(id, name, os, created_at, updated_at)
                 VALUES('h1', 'PC', 'windows', 1000, 1000)",
                [],
            )
            .unwrap();
        let wal_path = dir.path().join("active-wal-v11.db-wal");
        assert!(wal_path.exists(), "WAL should exist while reader holds tx");

        assert!(matches!(
            V11Database::validate_candidate(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("WAL sidecars")
        ));
        {
            let ro = V11Database::open_read_only(&db_path).unwrap();
            let count: i64 = ro
                .conn()
                .query_row("SELECT COUNT(*) FROM hosts WHERE id = 'h1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(count, 1);
        }

        // 2. Invalidating commit in WAL only (main DB still has schema_version='11')
        //    -> live `open` / `open_read_only` reject with UnsupportedSchema (proving WAL is
        //    never ignored) without mutating main or WAL; `validate_candidate` also rejects.
        writer
            .execute("DELETE FROM catalog_meta WHERE key = 'schema_version'", [])
            .unwrap();
        let main_before = fs::read(&db_path).unwrap();
        let wal_before = fs::read(&wal_path).unwrap();

        assert!(matches!(
            V11Database::validate_candidate(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("WAL sidecars")
        ));
        assert!(matches!(
            V11Database::open(&db_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
        ));
        assert!(matches!(
            V11Database::open_read_only(&db_path),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
        ));
        assert_eq!(fs::read(&db_path).unwrap(), main_before);
        assert_eq!(fs::read(&wal_path).unwrap(), wal_before);

        drop(rtx);
        drop(reader);
        drop(writer);
    }

    fn list_dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn review_item1_open_read_only_and_orphaned_wal_create_no_sidecars() {
        // Case A: Closed WAL-mode v11 DB inspected via validate_candidate() and
        // open_snapshot_read_only() must NEVER create -wal/-shm either while open or after closing.
        let dir_a = tempdir().unwrap();
        let db_a = dir_a.path().join("closed-wal-v11.db");
        make_standalone_v11(&db_a);
        let entries_before_a = list_dir_names(dir_a.path());
        let bytes_before_a = fs::read(&db_a).unwrap();

        V11Database::validate_candidate(&db_a).unwrap();
        assert_eq!(list_dir_names(dir_a.path()), entries_before_a);
        assert_eq!(fs::read(&db_a).unwrap(), bytes_before_a);

        {
            let snap_ro = V11Database::open_snapshot_read_only(&db_a).unwrap();
            assert_eq!(snap_ro.schema_version().unwrap(), V11_SCHEMA_VERSION);
            assert_eq!(snap_ro.catalog_generation().unwrap(), 1);
            // Crucial: check directory contents WHILE `snap_ro` is open!
            assert_eq!(
                list_dir_names(dir_a.path()),
                entries_before_a,
                "open_snapshot_read_only must not create -wal/-shm while open"
            );
            assert_eq!(fs::read(&db_a).unwrap(), bytes_before_a);
        }
        assert_eq!(list_dir_names(dir_a.path()), entries_before_a);
        assert_eq!(fs::read(&db_a).unwrap(), bytes_before_a);

        // Case B: Invalid v11 DB (missing schema_version) + empty orphaned `-wal` (no `-shm`):
        // validate_candidate / open_read_only / open must reject BEFORE opening SQLite
        // and must NOT create `-shm` or modify existing files.
        let dir_b = tempdir().unwrap();
        let db_b = dir_b.path().join("orphan-wal.db");
        make_standalone_v11(&db_b);
        mutate_v11_fixture(&db_b, "DELETE FROM catalog_meta WHERE key = 'schema_version';");
        let wal_b = dir_b.path().join("orphan-wal.db-wal");
        fs::write(&wal_b, b"").unwrap();

        let entries_before_b = list_dir_names(dir_b.path());
        let db_bytes_before_b = fs::read(&db_b).unwrap();
        let wal_bytes_before_b = fs::read(&wal_b).unwrap();

        assert!(matches!(
            V11Database::validate_candidate(&db_b),
            Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-wal'")
        ));
        assert!(matches!(
            V11Database::open_read_only(&db_b),
            Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-wal'")
        ));
        assert!(matches!(
            V11Database::open(&db_b),
            Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-wal'")
        ));
        assert_eq!(
            list_dir_names(dir_b.path()),
            entries_before_b,
            "rejection with orphaned -wal must not create -shm"
        );
        assert_eq!(fs::read(&db_b).unwrap(), db_bytes_before_b);
        assert_eq!(fs::read(&wal_b).unwrap(), wal_bytes_before_b);

        // Case C: Orphaned `-shm` without `-wal`, and `-journal` present -> rejected with zero changes.
        fs::remove_file(&wal_b).unwrap();
        let shm_b = dir_b.path().join("orphan-wal.db-shm");
        fs::write(&shm_b, b"").unwrap();
        let entries_shm = list_dir_names(dir_b.path());
        assert!(matches!(
            V11Database::validate_candidate(&db_b),
            Err(DbError::InvalidInput(ref m)) if m.contains("orphaned '-shm'")
        ));
        assert_eq!(list_dir_names(dir_b.path()), entries_shm);

        fs::remove_file(&shm_b).unwrap();
        let journal_b = dir_b.path().join("orphan-wal.db-journal");
        fs::write(&journal_b, b"").unwrap();
        let entries_journal = list_dir_names(dir_b.path());
        assert!(matches!(
            V11Database::validate_candidate(&db_b),
            Err(DbError::InvalidInput(ref m)) if m.contains("-journal")
        ));
        assert_eq!(list_dir_names(dir_b.path()), entries_journal);
    }

    #[test]
    fn review_item2_sqlite_prefix_like_wildcard_bypass_is_rejected() {
        let dir = tempdir().unwrap();

        // `sqliteXextra` view must NOT be treated as an internal `sqlite_*` object.
        let p_view = dir.path().join("sqliteXextra_view.db");
        make_standalone_v11(&p_view);
        mutate_v11_fixture(&p_view, "CREATE VIEW sqliteXextra AS SELECT 1;");
        assert_v11_rejected_and_immutable(&p_view, "unexpected view(s)");

        // Same check for a table whose name matches `sqlite_%` via LIKE wildcard `_`.
        let p_tbl = dir.path().join("sqliteXextra_table.db");
        make_standalone_v11(&p_tbl);
        mutate_v11_fixture(&p_tbl, "CREATE TABLE sqliteXextra(id INTEGER PRIMARY KEY) STRICT;");
        assert_v11_rejected_and_immutable(&p_tbl, "unexpected table 'sqliteXextra'");
    }

    #[test]
    fn review_item3_catalog_generation_rejects_corrupt_missing_zero_negative_and_overflow() {
        // 1. Direct method validation on an in-memory v11 DB.
        let db = V11Database::create_in_memory().unwrap();
        assert_eq!(db.catalog_generation().unwrap(), 1);

        for (raw, expected) in [("42", 42i64), ("9223372036854775807", i64::MAX)] {
            db.conn()
                .execute(
                    "UPDATE catalog_meta SET value = ?1 WHERE key = 'catalog_generation'",
                    [raw],
                )
                .unwrap();
            assert_eq!(db.catalog_generation().unwrap(), expected);
        }

        // Invalid values: non-numeric, zero, leading zero, negative, whitespace, overflow.
        for (bad, expected_substr) in [
            ("bad", "invalid catalog_meta catalog_generation"),
            ("", "invalid catalog_meta catalog_generation"),
            ("0", "must be >= 1, 0 is not allowed"),
            ("01", "invalid catalog_meta catalog_generation"),
            ("-1", "invalid catalog_meta catalog_generation"),
            (" 1 ", "invalid catalog_meta catalog_generation"),
            ("9223372036854775808", "overflows signed 64-bit integer"),
        ] {
            db.conn()
                .execute(
                    "UPDATE catalog_meta SET value = ?1 WHERE key = 'catalog_generation'",
                    [bad],
                )
                .unwrap();
            match db.catalog_generation() {
                Err(DbError::UnsupportedSchema(msg)) => assert!(
                    msg.contains(expected_substr),
                    "catalog_generation('{bad}') error '{msg}' did not contain '{expected_substr}'"
                ),
                other => panic!("expected UnsupportedSchema for '{bad}', got {other:?}"),
            }
        }

        // Missing row.
        db.conn()
            .execute("DELETE FROM catalog_meta WHERE key = 'catalog_generation'", [])
            .unwrap();
        assert!(matches!(
            db.catalog_generation(),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("missing required catalog_meta entry 'catalog_generation'")
        ));

        // 2. Standalone file validation also rejects corrupted/missing catalog_generation immutably.
        let dir = tempdir().unwrap();
        for (label, sql, expected_substr) in [
            (
                "bad",
                "UPDATE catalog_meta SET value = 'bad' WHERE key = 'catalog_generation';",
                "invalid catalog_meta catalog_generation",
            ),
            (
                "zero",
                "UPDATE catalog_meta SET value = '0' WHERE key = 'catalog_generation';",
                "0 is not allowed",
            ),
            (
                "negative",
                "UPDATE catalog_meta SET value = '-5' WHERE key = 'catalog_generation';",
                "invalid catalog_meta catalog_generation",
            ),
            (
                "overflow",
                "UPDATE catalog_meta SET value = '9223372036854775808' WHERE key = 'catalog_generation';",
                "overflows signed 64-bit integer",
            ),
            (
                "missing",
                "DELETE FROM catalog_meta WHERE key = 'catalog_generation';",
                "missing required catalog_meta entry 'catalog_generation'",
            ),
        ] {
            let p = dir.path().join(format!("gen_{label}.db"));
            make_standalone_v11(&p);
            mutate_v11_fixture(&p, sql);
            assert_v11_rejected_and_immutable(&p, expected_substr);
        }
    }

    #[test]
    fn review_item4_staging_cleanup_verifies_ownership_and_preserves_unowned_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target.db");

        // 1. Owned staging file is removed cleanly when identity matches.
        let (staging_ok, id_ok) = create_exclusive_staging_file(&target).unwrap();
        assert!(staging_ok.exists());
        cleanup_owned_staging_file(&staging_ok, &id_ok).unwrap();
        assert!(!staging_ok.exists());

        // 2. When ownership cannot be verified (None), file is preserved and error is reported.
        let unknown_file = dir.path().join("unknown-staging.tmp");
        fs::write(&unknown_file, b"keep-me").unwrap();
        let err = cleanup_owned_staging_file(&unknown_file, &None).unwrap_err();
        assert!(err.contains("preserved for safety"), "unexpected error: {err}");
        assert_eq!(fs::read(&unknown_file).unwrap(), b"keep-me");

        // 3. When identity does not match (simulated concurrent replacement), file is preserved.
        let replaced = dir.path().join("replaced-staging.tmp");
        fs::write(&replaced, b"new-owner-data").unwrap();
        #[cfg(unix)]
        let wrong_id = Some(FileIdentity { dev: 0, ino: 0 });
        #[cfg(windows)]
        let wrong_id = Some(FileIdentity {
            volume_serial_number: 0,
            file_index: 0,
        });
        #[cfg(not(any(unix, windows)))]
        let wrong_id = Some(FileIdentity { created: None });

        let err2 = cleanup_owned_staging_file(&replaced, &wrong_id).unwrap_err();
        assert!(
            err2.contains("identity changed") && err2.contains("preserving"),
            "unexpected error: {err2}"
        );
        assert_eq!(fs::read(&replaced).unwrap(), b"new-owner-data");
    }

    #[test]
    fn rereview_a_open_read_only_sees_subsequent_commits_and_enforces_query_only() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("live-ro-v11.db");
        make_standalone_v11(&db_path);

        // 1. Open live read-only connection when no sidecars exist yet.
        let ro = V11Database::open_read_only(&db_path).unwrap();
        assert_eq!(ro.catalog_generation().unwrap(), 1);

        // 2. Live read-only connection must refuse writes (dry-run / query_only purity).
        assert!(
            ro.conn()
                .execute(
                    "UPDATE catalog_meta SET value = '99' WHERE key = 'catalog_generation'",
                    [],
                )
                .is_err()
        );

        // 3. Another RW connection commits catalog_generation 1 -> 2.
        let rw = V11Database::open(&db_path).unwrap();
        rw.conn()
            .execute(
                "UPDATE catalog_meta SET value = '2' WHERE key = 'catalog_generation'",
                [],
            )
            .unwrap();

        // 4. Existing `ro` connection (no held read tx) MUST observe the committed update.
        assert_eq!(ro.catalog_generation().unwrap(), 2);
        let ro2 = V11Database::open_read_only(&db_path).unwrap();
        assert_eq!(ro2.catalog_generation().unwrap(), 2);

        // 5. While active WAL sidecars exist, `open_snapshot_read_only` refuses (immutable is
        //    reserved for closed standalone snapshots only).
        assert!(matches!(
            V11Database::open_snapshot_read_only(&db_path),
            Err(DbError::InvalidInput(ref m)) if m.contains("WAL sidecars")
        ));

        drop(ro2);
        drop(ro);
        drop(rw);
    }

    #[test]
    fn rereview_b_empty_or_uninitialized_wal_and_shm_rejected_without_mutating_shm() {
        let dir = tempdir().unwrap();

        for (label, corrupt_schema, shm_seed) in [
            ("valid_zero_shm", false, Vec::<u8>::new()),
            ("invalid_zero_shm", true, Vec::<u8>::new()),
            ("valid_zeroed_32k_shm", false, vec![0u8; 32_768]),
        ] {
            let sub = dir.path().join(label);
            fs::create_dir_all(&sub).unwrap();
            let db_path = sub.join("catalog.db");
            make_standalone_v11(&db_path);
            if corrupt_schema {
                mutate_v11_fixture(
                    &db_path,
                    "DELETE FROM catalog_meta WHERE key = 'schema_version';",
                );
            }

            let wal_path = sub.join("catalog.db-wal");
            let shm_path = sub.join("catalog.db-shm");
            fs::write(&wal_path, b"").unwrap();
            fs::write(&shm_path, &shm_seed).unwrap();

            let entries_before = list_dir_names(&sub);
            let db_before = fs::read(&db_path).unwrap();
            let wal_before = fs::read(&wal_path).unwrap();
            let shm_before = fs::read(&shm_path).unwrap();

            assert!(matches!(
                V11Database::validate_candidate(&db_path),
                Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
            ));
            assert!(matches!(
                V11Database::open_read_only(&db_path),
                Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
            ));
            assert!(matches!(
                V11Database::open(&db_path),
                Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
            ));
            assert!(matches!(
                V11Database::open_snapshot_read_only(&db_path),
                Err(DbError::InvalidInput(ref m)) if m.contains("'-shm'")
            ));

            assert_eq!(list_dir_names(&sub), entries_before);
            assert_eq!(fs::read(&db_path).unwrap(), db_before);
            assert_eq!(fs::read(&wal_path).unwrap(), wal_before);
            assert_eq!(
                fs::read(&shm_path).unwrap(),
                shm_before,
                "'-shm' was mutated (e.g. expanded 0 -> 32768) for case {label}"
            );
        }
    }

    #[test]
    fn rereview2_truncated_or_copied_wal_shm_rejected_without_mutating_shm() {
        let dir = tempdir().unwrap();
        let src_db = dir.path().join("src.db");
        make_standalone_v11(&src_db);

        // Hold an active connection that commits `DELETE FROM catalog_meta WHERE key='schema_version'`
        // into WAL without checkpointing.
        let writer = Connection::open(&src_db).unwrap();
        let reader = Connection::open(&src_db).unwrap();
        let rtx = reader.unchecked_transaction().unwrap();
        let _: i64 = rtx
            .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
            .unwrap();
        writer
            .execute("DELETE FROM catalog_meta WHERE key = 'schema_version'", [])
            .unwrap();

        let src_wal = sidecar_path(&src_db, "-wal");
        let src_shm = sidecar_path(&src_db, "-shm");
        let full_wal_bytes = fs::read(&src_wal).unwrap();
        let full_shm_bytes = fs::read(&src_shm).unwrap();
        let full_db_bytes = fs::read(&src_db).unwrap();
        assert!(
            full_wal_bytes.len() > 32,
            "expected committed WAL frames, got {} bytes",
            full_wal_bytes.len()
        );

        // Live source DB is rejected by live `open_read_only` due to deleted schema_version in WAL.
        assert!(matches!(
            V11Database::open_read_only(&src_db),
            Err(DbError::UnsupportedSchema(ref m)) if m.contains("schema_version")
        ));

        // Replicate the exact 3 copied cases (no open connection on copies):
        // 1) full WAL unchanged
        // 2) WAL truncated by 1 byte at the end
        // 3) WAL truncated to 32-byte header only
        let cases: &[(&str, &[u8], bool)] = &[
            ("full_wal", &full_wal_bytes, false),
            (
                "truncated_minus_1",
                &full_wal_bytes[..full_wal_bytes.len() - 1],
                true,
            ),
            ("header_only_32", &full_wal_bytes[..32], true),
        ];

        for &(label, wal_slice, is_truncated) in cases {
            let sub = dir.path().join(label);
            fs::create_dir_all(&sub).unwrap();
            let copy_db = sub.join("copy.db");
            let copy_wal = sidecar_path(&copy_db, "-wal");
            let copy_shm = sidecar_path(&copy_db, "-shm");

            fs::write(&copy_db, &full_db_bytes).unwrap();
            fs::write(&copy_wal, wal_slice).unwrap();
            fs::write(&copy_shm, &full_shm_bytes).unwrap();

            let entries_before = list_dir_names(&sub);

            // 1) `validate_candidate` MUST reject all 3 cases AND leave db, -wal, -shm 100% unchanged!
            let res = V11Database::validate_candidate(&copy_db);
            assert!(
                res.is_err(),
                "validate_candidate unexpectedly succeeded for {label}"
            );
            assert_eq!(list_dir_names(&sub), entries_before);
            assert_eq!(fs::read(&copy_db).unwrap(), full_db_bytes);
            assert_eq!(fs::read(&copy_wal).unwrap(), wal_slice);
            assert_eq!(
                fs::read(&copy_shm).unwrap(),
                full_shm_bytes,
                "validate_candidate mutated '-shm' bytes for {label}"
            );

            // 2) For the 2 truncated WAL cases, `open_read_only` and `open` MUST also reject
            //    BEFORE calling SQLite, leaving db, -wal, and -shm 100% unchanged!
            if is_truncated {
                assert!(matches!(
                    V11Database::open_read_only(&copy_db),
                    Err(DbError::InvalidInput(ref m)) if m.contains("truncated")
                ));
                assert!(matches!(
                    V11Database::open(&copy_db),
                    Err(DbError::InvalidInput(ref m)) if m.contains("truncated")
                ));
                assert_eq!(list_dir_names(&sub), entries_before);
                assert_eq!(fs::read(&copy_db).unwrap(), full_db_bytes);
                assert_eq!(fs::read(&copy_wal).unwrap(), wal_slice);
                assert_eq!(
                    fs::read(&copy_shm).unwrap(),
                    full_shm_bytes,
                    "open/open_read_only mutated '-shm' bytes for truncated case {label}"
                );
            }
        }

        drop(rtx);
        drop(reader);
        drop(writer);
    }
}
