//! Cross-platform Local IPC (Windows Named Pipe / Unix Domain Socket) for the Phase 6-2c
//! resident job manager (`wingpv daemon`).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §5.
//!
//! - Strictly safe Rust (`#![forbid(unsafe_code)]`) with zero TCP network listeners (ADR 0007).
//! - Windows: Named Pipe (`\\.\pipe\wingpv-daemon-<blake3_16hex>`) with `accept_remote = false`
//!   and a protected DACL granting access only to Owner (`OW`), LocalSystem (`SY`), and Built-in
//!   Administrators (`BA`) — never `Everyone`, `Authenticated Users`, or `Users`.
//! - Unix: Domain socket under `$XDG_RUNTIME_DIR` (or a user-scoped temp directory created with
//!   mode `0o700`), rejecting symlinks and setting socket permissions to `0o600`.
//! - Framing: newline-delimited JSON with explicit bounded line size (`MAX_IPC_LINE_BYTES`).

use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const IPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;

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
                .unwrap_or_else(|| {
                    let user_raw = std::env::var("USER")
                        .or_else(|_| std::env::var("LOGNAME"))
                        .unwrap_or_else(|_| "unknown".to_string());
                    let user_tag = &blake3::hash(user_raw.as_bytes()).to_hex()[..12];
                    std::env::temp_dir().join(format!("wingpv-ipc-{user_tag}"))
                });
            let socket_path = base_dir.join(format!("wingpv-daemon-{tag}.sock"));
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
    Shutdown {
        seq: u64,
    },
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
    while buf.ends_with(b"\n") || buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8 IPC line: {e}")))
}

/// Serialize `value` as a single JSON line followed by `\n` and flush `writer`.
pub fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let line = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("JSON encode failed: {e}")))?;
    if line.len() + 1 > MAX_IPC_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "IPC message exceeds maximum size of {MAX_IPC_LINE_BYTES} bytes ({})",
                line.len() + 1
            ),
        ));
    }
    writer.write_all(&line)?;
    writer.write_all(b"\n")?;
    writer.flush()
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
    /// Bind a Unix Domain Socket inside a `0o700` directory with socket permissions set to `0o600`.
    pub fn bind(endpoint: &IpcEndpoint) -> io::Result<Self> {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let sock_path = endpoint.socket_path().to_path_buf();
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent)?;
            let meta = fs::symlink_metadata(parent)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("IPC runtime directory '{}' must be a real directory", parent.display()),
                ));
            }
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        match fs::symlink_metadata(&sock_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing symlink at IPC socket path '{}'", sock_path.display()),
                    ));
                }
                fs::remove_file(&sock_path)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let inner = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            inner,
            socket_path: sock_path,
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
        let _ = std::fs::remove_file(&self.socket_path);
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
}

#[cfg(unix)]
impl IpcStream {
    pub fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(endpoint.socket_path())?;
        Ok(Self { inner: stream })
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
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests;
