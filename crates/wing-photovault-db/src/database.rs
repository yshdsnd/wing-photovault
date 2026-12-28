//! Catalog lifecycle and connection policy.
use crate::repo::schema::{read_and_validate_catalog_generation, validate_schema};
use crate::repo::{storage, SCHEMA_SQL};
use crate::{DbError, DbResult};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

fn configure_connection(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// Register SQLite `REGEXP` scalar function (`expr REGEXP pattern` -> `regexp(pattern, expr)`),
/// compiling each constant regex once per statement via SQLite auxiliary data.
fn register_regexp_function(conn: &Connection) -> DbResult<()> {
    use rusqlite::functions::FunctionFlags;

    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let re = ctx.get_or_create_aux(0, |vr| -> rusqlite::Result<regex::Regex> {
                let pat = vr.as_str()?;
                regex::RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| {
                        rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid regex '{pat}': {e}"),
                        )))
                    })
            })?;
            let is_match = match ctx.get_raw(1).as_str_or_null()? {
                Some(text) => re.is_match(text),
                None => false,
            };
            Ok(is_match)
        },
    )?;
    Ok(())
}

/// Catalog connection with separate creation and open paths.
pub struct Database {
    pub(crate) conn: Connection,
    pub(crate) host: Option<String>,
}

impl Database {
    pub fn validate_restore_source(path: &Path) -> DbResult<()> {
        let db = Self::open_snapshot_read_only(path)?;
        let mut errors = db.integrity_check()?;
        errors.extend(db.foreign_key_check()?);
        if !errors.is_empty() {
            return Err(DbError::InvalidInput(errors.join("; ")));
        }
        Ok(())
    }

    /// Bind status and statistics to the mount observations of this host.
    pub fn with_host(mut self, id: &str) -> Self {
        self.host = Some(id.into());
        self
    }

    /// Explicitly initialize a brand-new catalog at an unused `path`.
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
                format!("database path already exists: '{}'", path.display()),
            )));
        }
        if has_any_sidecar(path)? {
            return Err(DbError::InvalidInput(format!(
                "refusing to initialize database at '{}': SQLite sidecar (-wal/-shm/-journal) already exists",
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
            conn.execute_batch(SCHEMA_SQL)?;
            let catalog_id = uuid::Uuid::now_v7().to_string();
            conn.execute(
                "INSERT INTO catalog_meta (key, value, updated_at) VALUES ('catalog_id', ?1, datetime('now'))",
                rusqlite::params![catalog_id],
            )?;
            validate_schema(&conn)?;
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
                "database initialized at '{}', but staging cleanup could not complete: {cleanup_msg}",
                path.display()
            )));
        }

        Self::open(path)
    }

    /// Create an in-memory catalog for unit tests.
    pub fn open_in_memory() -> DbResult<Self> {
        let conn = Connection::open_in_memory()?;
        configure_connection(&conn)?;
        conn.execute_batch(SCHEMA_SQL)?;
        validate_schema(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn, host: None })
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

    /// Open an existing catalog in read-write mode.
    ///
    /// Never creates a missing file and never auto-initializes an empty or broken file.
    /// Validates the schema read-only before opening RW (using `immutable=1` for standalone
    /// files and strict WAL/SHM consistency checks for active WAL sessions), and re-validates
    /// on the opened file handle before applying any connection PRAGMA (`journal_mode = WAL`, etc.).
    pub fn open(path: &Path) -> DbResult<Self> {
        drop(open_validated_read_only_conn(path)?);

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // Connection-local busy_timeout before validating schema so concurrent writers do not
        // spuriously fail open() with SQLITE_BUSY.
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        // Re-validate on the opened handle before mutating any connection PRAGMAs
        // to defend against file replacement between preflight and open.
        validate_schema(&conn)?;
        configure_connection(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn, host: None })
    }

    /// Reuse the validated handle for a single preview. A closed WAL catalog
    /// must not acquire new -wal/-shm files simply because it was previewed.
    pub fn open_preview(path: &Path) -> DbResult<Self> {
        let conn = open_validated_read_only_conn(path)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn, host: None })
    }

    /// Open a live read-only connection after checking the existing catalog.
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        drop(open_validated_read_only_conn(path)?);
        let conn = open_ro_query_only(path)?;
        validate_schema(&conn)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn, host: None })
    }

    /// Open a closed, standalone catalog snapshot strictly read-only with `immutable=1`.
    ///
    /// Use this ONLY when the target file is guaranteed to have no concurrent writers
    /// (e.g. a closed backup snapshot or dedicated copy). Guarantees zero `-wal`/`-shm`
    /// creation both while open and after closing; rejects files that have active or
    /// unrecovered sidecars.
    pub fn open_snapshot_read_only(path: &Path) -> DbResult<Self> {
        let conn = open_strict_standalone_validated_conn(path)?;
        register_regexp_function(&conn)?;
        Ok(Self { conn, host: None })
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
            "database does not exist: '{}' (use explicit initialization to create a new catalog)",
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
            ".{base_name}.wingpv-init-{pid}-{nanos}-{attempt}.tmp"
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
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
        Err(format!(
            "failed to remove staging file(s): {}",
            errors.join("; ")
        ))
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
    validate_schema(&conn)?;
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

const WAL_RACE_RETRY_DELAYS_MS: &[u64] = &[10, 15, 20, 30, 40, 50, 75, 100];

fn is_transient_wal_race_error(err: &DbError) -> bool {
    match err {
        DbError::Io(e) => {
            matches!(
                e.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
            ) || matches!(e.raw_os_error(), Some(32 | 33))
        }
        DbError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _)) => matches!(
            ffi_err.code,
            rusqlite::ffi::ErrorCode::DatabaseBusy
                | rusqlite::ffi::ErrorCode::DatabaseLocked
                | rusqlite::ffi::ErrorCode::FileLockingProtocolFailed
                | rusqlite::ffi::ErrorCode::CannotOpen
        ),
        _ => false,
    }
}

/// Open an existing SQLite file strictly read-only and validate it against the catalog schema without
/// mutating input bytes or creating/expanding `-wal`/`-shm`/`-journal` sidecar files.
///
/// - Standalone files (no sidecars) are inspected with `immutable=1`, guaranteeing zero sidecars.
/// - Active WAL sessions (initialized `-shm` >= 32 KiB with valid header + valid `-wal`) are
///   inspected read-only with `query_only=ON` so committed WAL frames are never ignored.
/// - Unrecovered/partial/uninitialized sidecars are rejected BEFORE calling SQLite.
/// - Bounded retries handle transient concurrent WAL initialization / checkpoint races on Windows
///   and POSIX while preserving full sidecar and schema validation on every attempt.
fn open_validated_read_only_conn(path: &Path) -> DbResult<Connection> {
    ensure_existing_regular_file(path)?;

    let mut attempt = 0usize;
    loop {
        let sidecar_state = match inspect_sidecars(path) {
            Ok(state) => state,
            Err(err)
                if attempt < WAL_RACE_RETRY_DELAYS_MS.len()
                    && is_transient_wal_race_error(&err) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    WAL_RACE_RETRY_DELAYS_MS[attempt],
                ));
                attempt += 1;
                continue;
            }
            Err(err) => return Err(err),
        };

        let open_res: DbResult<Connection> = match sidecar_state {
            SidecarState::Standalone => open_standalone_immutable_conn(path),
            SidecarState::ActiveWal => open_ro_query_only(path),
            SidecarState::Unrecovered(reason) => {
                if attempt < WAL_RACE_RETRY_DELAYS_MS.len() {
                    std::thread::sleep(std::time::Duration::from_millis(
                        WAL_RACE_RETRY_DELAYS_MS[attempt],
                    ));
                    attempt += 1;
                    continue;
                }
                return Err(DbError::InvalidInput(format!(
                    "cannot inspect database '{}' read-only without side-effects: {reason}",
                    path.display()
                )));
            }
        };

        let conn_res = open_res.and_then(|conn| {
            validate_schema(&conn)?;
            Ok(conn)
        });

        match conn_res {
            Ok(conn) => return Ok(conn),
            Err(err)
                if attempt < WAL_RACE_RETRY_DELAYS_MS.len()
                    && is_transient_wal_race_error(&err) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    WAL_RACE_RETRY_DELAYS_MS[attempt],
                ));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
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
mod tests;
