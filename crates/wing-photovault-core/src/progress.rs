//! Structured JSONL job progress / lifecycle event contract (Phase 6).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §5.

use std::io::{self, Write};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};

pub const JOB_EVENT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobEventType {
    Progress,
    StateChanged,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEvent {
    pub schema_version: u32,
    pub event_type: JobEventType,
    pub event_seq: u64,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_id: Option<String>,
    pub done: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub bytes_done: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub ts_ns: i64,
}

impl JobEvent {
    pub fn now_ns() -> i64 {
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    }

    pub fn new(
        event_type: JobEventType,
        event_seq: u64,
        job_id: impl Into<String>,
        op: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: JOB_EVENT_SCHEMA_VERSION,
            event_type,
            event_seq,
            job_id: job_id.into(),
            attempt_id: None,
            op: op.into(),
            state: None,
            phase: None,
            storage_id: None,
            done: 0,
            total: None,
            unit: None,
            bytes_done: 0,
            bytes_total: None,
            rate_bps: None,
            eta_secs: None,
            message: None,
            error_code: None,
            ts_ns: Self::now_ns(),
        }
    }

    /// Serialize this event as a single-line JSON string (without trailing newline).
    pub fn to_json_line(&self) -> CoreResult<String> {
        serde_json::to_string(self).map_err(|e| {
            CoreError::ConfigInvalid(format!("failed to serialize job event JSON: {e}"))
        })
    }

    /// Parse and validate a single JSONL line into a `JobEvent`.
    pub fn from_json_line(line: &str) -> CoreResult<Self> {
        let ev: Self = serde_json::from_str(line.trim()).map_err(|e| {
            CoreError::ConfigInvalid(format!("failed to parse job event JSON: {e}"))
        })?;
        if ev.schema_version != JOB_EVENT_SCHEMA_VERSION {
            return Err(CoreError::ConfigInvalid(format!(
                "unsupported job event schema_version={}, expected {JOB_EVENT_SCHEMA_VERSION}",
                ev.schema_version
            )));
        }
        if ev.job_id.trim().is_empty() {
            return Err(CoreError::ConfigInvalid(
                "job event job_id must not be empty".into(),
            ));
        }
        if ev.op.trim().is_empty() {
            return Err(CoreError::ConfigInvalid(
                "job event op must not be empty".into(),
            ));
        }
        Ok(ev)
    }
}

/// Stateful JSONL emitter that assigns monotonically increasing `event_seq` values (1, 2, ...).
pub struct JobEventEmitter<W: Write> {
    writer: W,
    next_seq: u64,
}

impl<W: Write> JobEventEmitter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            next_seq: 1,
        }
    }

    pub fn emit(&mut self, mut event: JobEvent) -> io::Result<u64> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        event.schema_version = JOB_EVENT_SCHEMA_VERSION;
        event.event_seq = seq;
        if event.ts_ns == 0 {
            event.ts_ns = JobEvent::now_ns();
        }
        let line = serde_json::to_string(&event)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        Ok(seq)
    }

    pub fn into_inner(self) -> W {
        self.writer
    }
}

#[cfg(test)]
mod tests;
