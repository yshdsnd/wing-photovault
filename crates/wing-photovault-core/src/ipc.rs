//! Cross-platform Local IPC (Windows Named Pipe / Unix Domain Socket) for the Phase 6-2c
//! resident job manager (`wingpv daemon`).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §5.
//!
//! - Strictly safe Rust (`#![forbid(unsafe_code)]`) with zero TCP network listeners (ADR 0007).
//! - Windows: Named Pipe (`\\.\pipe\wingpv-daemon-<blake3_16hex>`) with `accept_remote = false`
//!   and a protected DACL granting access only to Owner (`OW`), LocalSystem (`SY`), and Built-in
//!   Administrators (`BA`) — never `Everyone`, `Authenticated Users`, or `Users`.
//! - Unix: Domain socket inside an app-dedicated, owner-verified `0o700` subdirectory
//!   (`<base_dir>/wingpv-ipc-<euid>/wingpv-daemon-<tag>.sock`), never modifying permissions of
//!   shared base directories like `$XDG_RUNTIME_DIR` or `/tmp`. Refuses symlinks and non-socket
//!   files, verifies socket ownership and `(dev, ino)` identity before removing on bind or drop.
//! - Framing: newline-delimited JSON with explicit bounded line size (`MAX_IPC_LINE_BYTES`),
//!   compacted summaries, chunked snapshots, heartbeats, and non-blocking deadline I/O.

use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const IPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;

const MAX_MESSAGE_BYTES: usize = 256;
const MAX_PHASE_BYTES: usize = 128;
const MAX_ERROR_CODE_BYTES: usize = 64;
const MAX_PROGRESS_UNIT_BYTES: usize = 32;
const IO_POLL_INTERVAL: Duration = Duration::from_millis(5);

fn is_false(b: &bool) -> bool {
    !*b
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let mut end = max_bytes - 3;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&s[..end]);
    out.push_str("...");
    out
}

/// Deterministic local IPC endpoint bound to a canonical catalog DB path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcEndpoint {
    tag: String,
    #[cfg(windows)]
    pipe_path: String,
    #[cfg(unix)]
    socket_path: PathBuf,
    display: String,
}

impl IpcEndpoint {
    pub fn for_catalog_path(canonical_catalog_path: &str) -> Self {
        let hash = blake3::hash(canonical_catalog_path.as_bytes()).to_hex();
        let tag = hash[..16].to_string();
        #[cfg(windows)]
        {
            let pipe_path = format!(r"\\.\pipe\wingpv-daemon-{tag}");
            let display = pipe_path.clone();
            Self {
                tag,
                pipe_path,
                display,
            }
        }
        #[cfg(unix)]
        {
            let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let uid_tag = current_effective_uid(&base_dir)
                .or_else(|_| current_effective_uid(&std::env::temp_dir()))
                .map(|uid| uid.to_string())
                .unwrap_or_else(|_| {
                    let user_raw = std::env::var("USER")
                        .or_else(|_| std::env::var("LOGNAME"))
                        .unwrap_or_else(|_| "unknown".to_string());
                    blake3::hash(user_raw.as_bytes()).to_hex()[..12].to_string()
                });
            let app_dir = base_dir.join(format!("wingpv-ipc-{uid_tag}"));
            let socket_path = app_dir.join(format!("wingpv-daemon-{tag}.sock"));
            let display = socket_path.to_string_lossy().into_owned();
            Self {
                tag,
                socket_path,
                display,
            }
        }
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub fn display(&self) -> &str {
        &self.display
    }

    #[cfg(windows)]
    pub fn pipe_path(&self) -> &str {
        &self.pipe_path
    }

    #[cfg(unix)]
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }
}

/// Request envelope sent from IPC clients (`wingpv daemon status/stop/watch`, GUI) to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Status,
    Snapshot,
    Subscribe,
    Wake,
    Shutdown,
}

/// Live summary of the resident job manager process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub protocol_version: u32,
    pub pid: u32,
    pub catalog_path: String,
    pub host_id: String,
    pub endpoint: String,
    pub uptime_ms: u64,
    pub ticks: u64,
    pub in_flight_workers: usize,
    pub active_jobs: usize,
    pub queued_jobs: usize,
    pub preempted_jobs: usize,
    pub subscribers: usize,
    pub idle: bool,
}

/// Compact serializable job summary transmitted over Local IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonJobSummary {
    pub job_id: String,
    pub op_type: String,
    pub state: String,
    pub pause_reason: Option<String>,
    pub priority: String,
    pub phase: Option<String>,
    pub progress_done: u64,
    pub progress_total: Option<u64>,
    pub progress_unit: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub rate_bps: Option<u64>,
    pub eta_secs: Option<u64>,
    pub message: Option<String>,
    pub error_code: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    #[serde(default)]
    pub resumable: bool,
}

impl DaemonJobSummary {
    /// Enforce UTF-8-safe byte caps on free-form string fields so every individual job summary
    /// remains strictly bounded well below [`MAX_IPC_LINE_BYTES`].
    pub fn compact_for_ipc(mut self) -> Self {
        self.message = self
            .message
            .map(|m| truncate_utf8_bytes(&m, MAX_MESSAGE_BYTES));
        self.phase = self.phase.map(|p| truncate_utf8_bytes(&p, MAX_PHASE_BYTES));
        self.error_code = self
            .error_code
            .map(|c| truncate_utf8_bytes(&c, MAX_ERROR_CODE_BYTES));
        self.progress_unit = self
            .progress_unit
            .map(|u| truncate_utf8_bytes(&u, MAX_PROGRESS_UNIT_BYTES));
        self
    }
}

/// Single-line response envelope for request/response IPC operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    pub protocol_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<DaemonStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Vec<DaemonJobSummary>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_jobs: Option<usize>,
}

impl DaemonResponse {
    pub fn ok_empty() -> Self {
        Self {
            ok: true,
            protocol_version: IPC_PROTOCOL_VERSION,
            error: None,
            status: None,
            seq: None,
            jobs: None,
            truncated: false,
            total_jobs: None,
        }
    }

    pub fn ok_status(status: DaemonStatus) -> Self {
        Self {
            ok: true,
            protocol_version: IPC_PROTOCOL_VERSION,
            error: None,
            status: Some(status),
            seq: None,
            jobs: None,
            truncated: false,
            total_jobs: None,
        }
    }

    pub fn ok_snapshot(seq: u64, jobs: Vec<DaemonJobSummary>) -> Self {
        Self {
            ok: true,
            protocol_version: IPC_PROTOCOL_VERSION,
            error: None,
            status: None,
            seq: Some(seq),
            jobs: Some(jobs),
            truncated: false,
            total_jobs: None,
        }
    }

    /// Build a single-frame `Snapshot` response guaranteed to fit within `max_line_bytes` (incl.
    /// trailing `\n`), setting `truncated = true` and `total_jobs = Some(n)` if any jobs were
    /// omitted.
    pub fn ok_snapshot_bounded(seq: u64, jobs: &[DaemonJobSummary], max_line_bytes: usize) -> Self {
        let total = jobs.len();
        let mut packed: Vec<DaemonJobSummary> = Vec::with_capacity(total);
        let mut truncated = false;

        for job in jobs {
            let candidate = job.clone().compact_for_ipc();
            packed.push(candidate);
            let probe = Self {
                ok: true,
                protocol_version: IPC_PROTOCOL_VERSION,
                error: None,
                status: None,
                seq: Some(seq),
                jobs: Some(packed.clone()),
                truncated: true,
                total_jobs: Some(total),
            };
            let encoded_len = serde_json::to_vec(&probe)
                .map(|v| v.len() + 1)
                .unwrap_or(usize::MAX);
            if encoded_len > max_line_bytes {
                packed.pop();
                truncated = true;
                break;
            }
        }

        if packed.len() < total {
            truncated = true;
        }
        Self {
            ok: true,
            protocol_version: IPC_PROTOCOL_VERSION,
            error: None,
            status: None,
            seq: Some(seq),
            jobs: Some(packed),
            truncated,
            total_jobs: if truncated { Some(total) } else { None },
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            protocol_version: IPC_PROTOCOL_VERSION,
            error: Some(msg.into()),
            status: None,
            seq: None,
            jobs: None,
            truncated: false,
            total_jobs: None,
        }
    }
}

/// Streaming event envelope emitted after a client sends `DaemonRequest::Subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    Snapshot {
        protocol_version: u32,
        seq: u64,
        chunk_index: usize,
        chunk_count: usize,
        done: bool,
        jobs: Vec<DaemonJobSummary>,
    },
    Upsert {
        seq: u64,
        job: Box<DaemonJobSummary>,
    },
    Remove {
        seq: u64,
        job_id: String,
    },
    Heartbeat {
        seq: u64,
    },
    Shutdown {
        seq: u64,
    },
}

/// Partition compacted `jobs` into one or more `DaemonEvent::Snapshot` chunks so that every
/// serialized JSON line (including trailing `\n`) fits strictly within `max_line_bytes`.
pub fn chunk_snapshot_events(
    seq: u64,
    jobs: &[DaemonJobSummary],
    max_line_bytes: usize,
) -> Vec<DaemonEvent> {
    if jobs.is_empty() {
        return vec![DaemonEvent::Snapshot {
            protocol_version: IPC_PROTOCOL_VERSION,
            seq,
            chunk_index: 0,
            chunk_count: 1,
            done: true,
            jobs: Vec::new(),
        }];
    }

    let worst_idx = jobs.len();
    let mut chunks: Vec<Vec<DaemonJobSummary>> = Vec::new();
    let mut current: Vec<DaemonJobSummary> = Vec::new();

    for raw in jobs {
        let compact = raw.clone().compact_for_ipc();
        current.push(compact);
        let probe = DaemonEvent::Snapshot {
            protocol_version: IPC_PROTOCOL_VERSION,
            seq,
            chunk_index: worst_idx,
            chunk_count: worst_idx,
            done: false,
            jobs: current.clone(),
        };
        let encoded_len = serde_json::to_vec(&probe)
            .map(|v| v.len() + 1)
            .unwrap_or(usize::MAX);
        if encoded_len > max_line_bytes {
            let overflow = current.pop().expect("just pushed");
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            current.push(overflow);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }

    let chunk_count = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(chunk_index, chunk)| DaemonEvent::Snapshot {
            protocol_version: IPC_PROTOCOL_VERSION,
            seq,
            chunk_index,
            chunk_count,
            done: chunk_index + 1 == chunk_count,
            jobs: chunk,
        })
        .collect()
}

/// Read a single UTF-8 newline-delimited line up to `max_bytes`, failing closed with
/// `ErrorKind::InvalidData` if the input exceeds `max_bytes`.
pub fn read_bounded_line<R: Read>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if total == 0 {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC message exceeds maximum size of {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            break;
        }
        let chunk_len = chunk.len();
        if total.saturating_add(chunk_len) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPC message exceeds maximum size of {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(chunk);
        total += chunk_len;
        reader.consume(chunk_len);
    }
    trim_crlf(&mut buf);
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8 IPC line: {e}")))
}

/// Read a single UTF-8 newline-delimited line up to `max_bytes` within `timeout` using
/// non-blocking reads so stalled clients can never hang daemon connection threads.
pub fn read_bounded_line_with_timeout(
    stream: &mut IpcStream,
    max_bytes: usize,
    timeout: Duration,
) -> io::Result<Option<String>> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];

    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                // On Windows, interprocess's `downgrade_eof` maps `ERROR_NO_DATA (232)` in
                // PIPE_NOWAIT mode to `Ok(0)`, so retry until `deadline` before treating it as
                // a timeout/EOF.
                #[cfg(windows)]
                {
                    if buf.is_empty() {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "timed out waiting for IPC request line",
                            ));
                        }
                        thread::sleep(IO_POLL_INTERVAL);
                        continue;
                    }
                    break;
                }
                #[cfg(not(windows))]
                {
                    if buf.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
            }
            Ok(_) => {
                if buf.len() + 1 > max_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("IPC message exceeds maximum size of {max_bytes} bytes"),
                    ));
                }
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for IPC request line",
                    ));
                }
                thread::sleep(IO_POLL_INTERVAL);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    trim_crlf(&mut buf);
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8 IPC line: {e}")))
}

fn trim_crlf(buf: &mut Vec<u8>) {
    while buf.ends_with(b"\n") || buf.ends_with(b"\r") {
        buf.pop();
    }
}

/// Serialize `value` as a single JSON line followed by `\n` and flush `writer`.
pub fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("JSON encode failed: {e}")))?;
    line.push(b'\n');
    if line.len() > MAX_IPC_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "IPC message exceeds maximum size of {MAX_IPC_LINE_BYTES} bytes ({})",
                line.len()
            ),
        ));
    }
    writer.write_all(&line)?;
    writer.flush()
}

/// Serialize `value` as a single JSON line and write it within `timeout` using non-blocking I/O
/// so disconnected or slow clients cannot block daemon threads indefinitely.
///
/// Deliberately omits `flush()` because `IpcStream` is unbuffered and Windows `interprocess`
/// implements `flush()` via synchronous `FlushFileBuffers()`, which ignores `PIPE_NOWAIT` and
/// blocks until the peer reads. On Windows `PIPE_NOWAIT`, `WriteFile` may also return `Ok(0)`
/// when the kernel pipe buffer is full, so `Ok(0)` is retried until `deadline`.
pub fn write_json_line_with_timeout<T: Serialize>(
    stream: &mut IpcStream,
    value: &T,
    timeout: Duration,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("JSON encode failed: {e}")))?;
    line.push(b'\n');
    if line.len() > MAX_IPC_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "IPC message exceeds maximum size of {MAX_IPC_LINE_BYTES} bytes ({})",
                line.len()
            ),
        ));
    }

    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let mut written = 0usize;
    while written < line.len() {
        match stream.write(&line[written..]) {
            Ok(0) => {
                if Instant::now() >= deadline {
                    stream.assume_flushed();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out writing IPC message",
                    ));
                }
                thread::sleep(IO_POLL_INTERVAL);
            }
            Ok(n) => {
                written += n;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    stream.assume_flushed();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out writing IPC message",
                    ));
                }
                thread::sleep(IO_POLL_INTERVAL);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                stream.assume_flushed();
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Wait briefly for the peer to finish reading and close its half of a single-shot RPC stream
/// (preventing premature disconnect from discarding unread bytes on server handle drop) while
/// bounding the wait to `timeout` against stalled peers.
#[cfg(unix)]
pub fn wait_for_peer_close(stream: &mut IpcStream, timeout: Duration) {
    let _ = stream.set_nonblocking(true);
    let deadline = Instant::now() + timeout;
    let mut scratch = [0u8; 64];
    while Instant::now() < deadline {
        match stream.read(&mut scratch) {
            Ok(0) => return,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(IO_POLL_INTERVAL);
            }
            Err(_) => return,
        }
    }
}

/// Windows variant: poll peer liveness via 0-byte writes up to `timeout`, then call
/// `assume_flushed()` so dropping the stream closes the handle immediately instead of leaking it
/// into `interprocess`'s blocking `linger_pool` when a peer stops reading.
#[cfg(windows)]
pub fn wait_for_peer_close(stream: &mut IpcStream, timeout: Duration) {
    let _ = stream.set_nonblocking(true);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match stream.write(&[]) {
            Ok(_) => thread::sleep(IO_POLL_INTERVAL),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(IO_POLL_INTERVAL);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    stream.assume_flushed();
}

#[cfg(unix)]
fn current_effective_uid(dir: &std::path::Path) -> io::Result<u32> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::MetadataExt;

    let pid = std::process::id();
    for attempt in 0u32..16 {
        let probe = dir.join(format!(".wingpv-uid-probe-{pid}-{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                let uid = file.metadata()?.uid();
                let _ = std::fs::remove_file(&probe);
                return Ok(uid);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate temporary UID probe file",
    ))
}

#[cfg(unix)]
fn ensure_private_ipc_dir(app_dir: &std::path::Path, euid: u32) -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    match fs::symlink_metadata(app_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "IPC runtime directory '{}' must be a real directory",
                        app_dir.display()
                    ),
                ));
            }
            if meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "IPC runtime directory '{}' is owned by uid {}, expected {euid}",
                        app_dir.display(),
                        meta.uid()
                    ),
                ));
            }
            if (meta.mode() & 0o077) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "IPC runtime directory '{}' has overly permissive mode {:o}; expected 0700",
                        app_dir.display(),
                        meta.mode() & 0o777
                    ),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Create ONLY the app-dedicated subdirectory — never chmod the parent base_dir!
            fs::create_dir(app_dir)?;
            fs::set_permissions(app_dir, fs::Permissions::from_mode(0o700))?;
            let meta = fs::symlink_metadata(app_dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "IPC runtime directory '{}' failed ownership verification after creation",
                        app_dir.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Server-side Local IPC listener.
#[cfg(windows)]
pub struct IpcListener {
    inner: interprocess::os::windows::named_pipe::PipeListener<
        interprocess::os::windows::named_pipe::pipe_mode::Bytes,
        interprocess::os::windows::named_pipe::pipe_mode::Bytes,
    >,
}

#[cfg(unix)]
pub struct IpcListener {
    inner: std::os::unix::net::UnixListener,
    socket_path: PathBuf,
    socket_identity: (u64, u64),
}

#[cfg(windows)]
impl IpcListener {
    /// Bind a Windows Named Pipe with `accept_remote = false` and a protected DACL granting full
    /// access only to Owner (`OW`), LocalSystem (`SY`), and Built-in Administrators (`BA`).
    pub fn bind(endpoint: &IpcEndpoint) -> io::Result<Self> {
        use interprocess::os::windows::named_pipe::{pipe_mode, PipeListenerOptions, PipeMode};
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        use std::borrow::Cow;
        use widestring::{u16cstr, U16CString};

        let sd = SecurityDescriptor::deserialize(u16cstr!(
            "D:P(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)"
        ))?;
        let pipe_name = U16CString::from_str(endpoint.pipe_path())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let mut opts = PipeListenerOptions::new();
        opts.path = Cow::Owned(pipe_name);
        opts.mode = PipeMode::Bytes;
        opts.accept_remote = false;
        opts.input_buffer_size_hint = MAX_IPC_LINE_BYTES as u32;
        opts.output_buffer_size_hint = MAX_IPC_LINE_BYTES as u32;
        opts.security_descriptor = Some(sd);
        opts.inheritable = false;
        let inner = opts.create::<pipe_mode::Bytes, pipe_mode::Bytes>()?;
        Ok(Self { inner })
    }

    pub fn accept(&self) -> io::Result<IpcStream> {
        let stream = self.inner.accept()?;
        Ok(IpcStream { inner: stream })
    }
}

#[cfg(unix)]
impl IpcListener {
    /// Bind a Unix Domain Socket inside an app-dedicated `0o700` directory with socket
    /// permissions set to `0o600`. Refuses symlinks, non-socket files, and live sockets.
    pub fn bind(endpoint: &IpcEndpoint) -> io::Result<Self> {
        use std::fs;
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        use std::os::unix::net::{UnixListener, UnixStream};

        let sock_path = endpoint.socket_path().to_path_buf();
        let parent = sock_path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC socket path must have a parent directory",
            )
        })?;
        let grand_parent = parent.parent().unwrap_or(parent);
        let euid = current_effective_uid(grand_parent)
            .or_else(|_| current_effective_uid(&std::env::temp_dir()))?;
        ensure_private_ipc_dir(parent, euid)?;

        match fs::symlink_metadata(&sock_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "refusing to remove non-socket file at IPC socket path '{}'",
                            sock_path.display()
                        ),
                    ));
                }
                if meta.uid() != euid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "IPC socket '{}' is owned by uid {}, expected {euid}",
                            sock_path.display(),
                            meta.uid()
                        ),
                    ));
                }
                match UnixStream::connect(&sock_path) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            format!(
                                "IPC socket '{}' is already in use by a live daemon",
                                sock_path.display()
                            ),
                        ));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                        ) =>
                    {
                        fs::remove_file(&sock_path)?;
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        let inner = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        let bound_meta = fs::symlink_metadata(&sock_path)?;
        let socket_identity = (bound_meta.dev(), bound_meta.ino());
        Ok(Self {
            inner,
            socket_path: sock_path,
            socket_identity,
        })
    }

    pub fn accept(&self) -> io::Result<IpcStream> {
        let (stream, _) = self.inner.accept()?;
        Ok(IpcStream { inner: stream })
    }
}

#[cfg(unix)]
impl Drop for IpcListener {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if let Ok(meta) = std::fs::symlink_metadata(&self.socket_path) {
            if !meta.file_type().is_symlink()
                && meta.file_type().is_socket()
                && (meta.dev(), meta.ino()) == self.socket_identity
            {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
    }
}

/// Connected bidirectional Local IPC stream.
#[cfg(windows)]
pub struct IpcStream {
    inner: interprocess::os::windows::named_pipe::DuplexPipeStream<
        interprocess::os::windows::named_pipe::pipe_mode::Bytes,
    >,
}

#[cfg(unix)]
pub struct IpcStream {
    inner: std::os::unix::net::UnixStream,
}

#[cfg(windows)]
impl IpcStream {
    pub fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        use interprocess::os::windows::named_pipe::{pipe_mode, DuplexPipeStream};
        let stream = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path(endpoint.pipe_path())?;
        Ok(Self { inner: stream })
    }

    /// Connect to a Windows Named Pipe with an explicit wait bound so a stalled listener cannot
    /// block callers indefinitely in `ConnectWaitMode::Unbounded`.
    pub fn connect_with_timeout(endpoint: &IpcEndpoint, timeout: Duration) -> io::Result<Self> {
        use interprocess::os::windows::named_pipe::{pipe_mode, DuplexPipeStream};
        use interprocess::ConnectWaitMode;
        let stream = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path_with_wait_mode(
            endpoint.pipe_path(),
            ConnectWaitMode::Timeout(timeout),
        )?;
        Ok(Self { inner: stream })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.inner.set_nonblocking(nonblocking)
    }
}

#[cfg(unix)]
fn create_unix_stream_socket(nonblocking: bool) -> io::Result<std::os::unix::io::OwnedFd> {
    use rustix::net::{AddressFamily, SocketType};

    #[cfg(not(target_vendor = "apple"))]
    {
        use rustix::net::{socket_with, SocketFlags};
        let mut flags = SocketFlags::CLOEXEC;
        if nonblocking {
            flags |= SocketFlags::NONBLOCK;
        }
        socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None).map_err(io::Error::from)
    }

    #[cfg(target_vendor = "apple")]
    {
        use rustix::io::{fcntl_setfd, ioctl_fionbio, FdFlags};
        use rustix::net::socket;
        let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None).map_err(io::Error::from)?;
        fcntl_setfd(&fd, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        if nonblocking {
            ioctl_fionbio(&fd, true).map_err(io::Error::from)?;
        }
        Ok(fd)
    }
}

#[cfg(unix)]
impl IpcStream {
    pub fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(endpoint.socket_path())?;
        Ok(Self { inner: stream })
    }

    /// Connect to a Unix Domain Socket using a non-blocking socket created before `connect()`
    /// so both listen-backlog saturation (`EAGAIN`/`EWOULDBLOCK`) and pending handshakes
    /// (`EINPROGRESS`) are strictly bounded by `timeout`.
    pub fn connect_with_timeout(endpoint: &IpcEndpoint, timeout: Duration) -> io::Result<Self> {
        use rustix::event::{poll, Nsecs, PollFd, PollFlags, Secs, Timespec};
        use rustix::io::Errno;
        use rustix::net::sockopt::socket_error;
        use rustix::net::{connect, SocketAddrUnix};

        let fd = create_unix_stream_socket(true)?;
        let addr = SocketAddrUnix::new(endpoint.socket_path())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let deadline = Instant::now() + timeout;

        loop {
            match connect(&fd, &addr) {
                Ok(()) => break,
                Err(Errno::INTR) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out connecting to IPC endpoint",
                        ));
                    }
                }
                Err(Errno::AGAIN) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out connecting to IPC endpoint (backlog full)",
                        ));
                    }
                    let remain = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(IO_POLL_INTERVAL.min(remain));
                }
                Err(Errno::INPROGRESS) => {
                    loop {
                        let remain = deadline.saturating_duration_since(Instant::now());
                        if remain.is_zero() {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "timed out connecting to IPC endpoint",
                            ));
                        }
                        let ts = Timespec {
                            tv_sec: Secs::try_from(remain.as_secs()).unwrap_or(Secs::MAX),
                            tv_nsec: remain.subsec_nanos() as Nsecs,
                        };
                        let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                        match poll(&mut fds, Some(&ts)) {
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "timed out connecting to IPC endpoint",
                                ));
                            }
                            Ok(_) => {
                                match socket_error(&fd).map_err(io::Error::from)? {
                                    Ok(()) => break,
                                    Err(err) => return Err(io::Error::from(err)),
                                }
                            }
                            Err(Errno::INTR) => continue,
                            Err(err) => return Err(io::Error::from(err)),
                        }
                    }
                    break;
                }
                Err(err) => return Err(io::Error::from(err)),
            }
        }

        let stream = std::os::unix::net::UnixStream::from(fd);
        stream.set_nonblocking(false)?;
        Ok(Self { inner: stream })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.inner.set_nonblocking(nonblocking)
    }
}

impl IpcStream {
    /// Mark buffered output as flushed so dropping this stream closes the underlying OS handle
    /// immediately (on Windows, bypassing `interprocess`'s background `linger_pool`).
    pub fn assume_flushed(&self) {
        #[cfg(windows)]
        {
            self.inner.assume_flushed();
        }
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        // On Windows, `interprocess`'s `DuplexPipeStream` is unbuffered and implements `flush()`
        // via synchronous `FlushFileBuffers()`, which blocks until the peer reads or closes.
        #[cfg(windows)]
        {
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.inner.flush()
        }
    }
}

#[cfg(test)]
mod tests;
