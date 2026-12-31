use serde::{Deserialize, Serialize};
use wing_photovault_core::safety_lock::LockMode;

use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Pausing,
    Paused,
    Cancelling,
    Cancelled,
    Interrupted,
    Recovering,
    Blocked,
    Completed,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Cancelling => "cancelling",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Recovering => "recovering",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "pausing" => Ok(Self::Pausing),
            "paused" => Ok(Self::Paused),
            "cancelling" => Ok(Self::Cancelling),
            "cancelled" => Ok(Self::Cancelled),
            "interrupted" => Ok(Self::Interrupted),
            "recovering" => Ok(Self::Recovering),
            "blocked" => Ok(Self::Blocked),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(DbError::InvalidInput(format!("unknown job state: '{other}'"))),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }

    pub fn is_live_worker_state(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Pausing | Self::Cancelling | Self::Recovering
        )
    }

    /// Strict ADR 0013 §3 state transition matrix (including crash / abnormal transitions).
    pub fn can_transition_to(self, next: Self) -> bool {
        use JobState::*;
        matches!(
            (self, next),
            (Queued, Running | Blocked | Cancelled)
                | (
                    Running,
                    Completed | Failed | Blocked | Pausing | Cancelling | Interrupted
                )
                | (Pausing, Paused | Completed | Cancelling | Interrupted)
                | (Paused, Queued | Cancelled)
                | (Cancelling, Cancelled | Interrupted)
                | (Interrupted, Recovering)
                | (Recovering, Queued | Blocked | Interrupted)
                | (Blocked, Queued | Cancelled)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    User,
    Preempted,
}

impl PauseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Preempted => "preempted",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "user" => Ok(Self::User),
            "preempted" => Ok(Self::Preempted),
            other => Err(DbError::InvalidInput(format!(
                "unknown pause_reason: '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRequest {
    #[default]
    None,
    Pause,
    Cancel,
}

impl ControlRequest {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pause => "pause",
            Self::Cancel => "cancel",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "none" => Ok(Self::None),
            "pause" => Ok(Self::Pause),
            "cancel" => Ok(Self::Cancel),
            other => Err(DbError::InvalidInput(format!(
                "unknown control_request: '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPriority {
    High,
    #[default]
    Normal,
    Low,
}

impl JobPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "high" => Ok(Self::High),
            "normal" => Ok(Self::Normal),
            "low" => Ok(Self::Low),
            other => Err(DbError::InvalidInput(format!(
                "unknown job priority: '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumePolicy {
    Auto,
    #[default]
    Manual,
}

impl ResumePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "auto" => Ok(Self::Auto),
            "manual" => Ok(Self::Manual),
            other => Err(DbError::InvalidInput(format!(
                "unknown resume_policy: '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Catalog,
    Storage,
    IoGroup,
}

impl ResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Storage => "storage",
            Self::IoGroup => "io_group",
        }
    }

    pub fn parse(raw: &str) -> DbResult<Self> {
        match raw {
            "catalog" => Ok(Self::Catalog),
            "storage" => Ok(Self::Storage),
            "io_group" => Ok(Self::IoGroup),
            other => Err(DbError::InvalidInput(format!(
                "unknown resource_kind: '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResourceSpec {
    pub kind: ResourceKind,
    pub id: String,
    pub mode: LockMode,
}

#[derive(Debug, Clone)]
pub struct NewJobInput {
    pub catalog_path: String,
    pub catalog_id: Option<String>,
    pub host_id: String,
    pub op_type: String,
    pub op_group_id: Option<String>,
    pub args_json: String,
    pub priority: JobPriority,
    pub resume_policy: ResumePolicy,
    pub resources: Vec<JobResourceSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub catalog_path: String,
    pub catalog_id: Option<String>,
    pub host_id: String,
    pub op_type: String,
    pub op_group_id: Option<String>,
    pub args_json: String,
    #[serde(default)]
    pub resumable: bool,
    pub state: JobState,
    pub pause_reason: Option<PauseReason>,
    pub control_request: ControlRequest,
    pub priority: JobPriority,
    pub resume_policy: ResumePolicy,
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
    pub resources: Vec<JobResourceSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAttempt {
    pub attempt_id: String,
    pub job_id: String,
    pub attempt_no: i64,
    pub worker_token: String,
    pub pid: u32,
    pub started_at: i64,
    pub heartbeat_at: i64,
    pub finished_at: Option<i64>,
    pub exit_code: Option<i32>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct JobProgressUpdate {
    pub phase: Option<String>,
    pub progress_done: u64,
    pub progress_total: Option<u64>,
    pub progress_unit: Option<String>,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub rate_bps: Option<u64>,
    pub eta_secs: Option<u64>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct JobFilter {
    pub catalog_path: Option<String>,
    pub states: Vec<JobState>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulableJob {
    pub job: JobRecord,
    pub latest_attempt_no: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRunRecord {
    pub catalog_path: String,
    pub host_id: String,
    pub task_id: String,
    pub last_triggered_at: Option<i64>,
    pub last_job_id: Option<String>,
    pub last_outcome: Option<String>,
    pub consecutive_failures: u32,
    pub coalesced_missed: u64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ScheduleTriggerInput {
    pub task_id: String,
    pub every_ns: i64,
    pub max_consecutive_failures: u32,
    pub max_queued_jobs: usize,
    pub now_ns: i64,
    pub job: NewJobInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScheduleTriggerOutcome {
    Enqueued {
        job_id: String,
        coalesced_missed: u64,
    },
    NotDue {
        next_due_at: i64,
    },
    SkippedActive {
        job_id: String,
    },
    SkippedMaxFailures {
        consecutive_failures: u32,
    },
    SkippedQueueFull {
        queued_count: usize,
        max_queued_jobs: usize,
    },
}
