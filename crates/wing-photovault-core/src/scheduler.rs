//! Pure, deterministic resource scheduler for Phase 6 job arbitration.
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §4.2.
//!
//! - Separate from Safety Locks (§4.1): Safety Locks remain mandatory inside each worker to
//!   protect data integrity; this scheduler arbitrates priority, `max_concurrent_jobs`, physical
//!   device / `io_group` contention, cooperative preemption, and `Paused(Preempted)` requeueing.
//! - Pure logic with zero filesystem or SQLite I/O so scheduling decisions are deterministic and
//!   exhaustively unit-testable.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::MediaType;
use crate::safety_lock::LockMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerPriority {
    Low = 0,
    Normal = 1,
    High = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerResourceKind {
    Catalog,
    Storage,
    IoGroup,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SchedulerResource {
    pub kind: SchedulerResourceKind,
    pub id: String,
    pub mode: LockMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledJobView {
    pub job_id: String,
    pub op_type: String,
    pub priority: SchedulerPriority,
    pub preemptible: bool,
    pub created_at: i64,
    pub resources: Vec<SchedulerResource>,
    pub is_draining: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    pub max_concurrent_jobs: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_concurrent_jobs: 2,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulerDecision {
    pub dispatch_job_ids: Vec<String>,
    pub preempt_job_ids: Vec<String>,
    pub requeue_preempted_job_ids: Vec<String>,
}

/// Returns whether `op_type` may be cooperatively preempted by a higher-priority job.
///
/// Fail Closed: only resumable read/sync background operations (`scan`, `verify`, `backup`)
/// are preemptible. Destructive, card-ingest, restore, and unknown operations are never preempted.
pub fn is_op_preemptible(op_type: &str) -> bool {
    matches!(op_type, "scan" | "verify" | "backup")
}

/// Expand `Storage` resources with their effective physical `IoGroup` resources based on `cfg`.
///
/// - `Exclusive` storage access always maps to `Exclusive` `IoGroup` access.
/// - `Shared` access on mechanical/network/removable media (`HDD`, `NAS`, `Removable`) also maps
///   to `Exclusive` `IoGroup` access to avoid concurrent head thrashing / bandwidth saturation.
/// - `Shared` access on `NVMe` / `SSD` remains `Shared` on the `IoGroup`.
/// - Duplicate `(kind, id)` entries are merged by upgrading `Shared` + `Exclusive` -> `Exclusive`.
pub fn expand_resources_with_io_groups(
    cfg: &Config,
    base_resources: &[SchedulerResource],
) -> Vec<SchedulerResource> {
    let mut merged: BTreeMap<(SchedulerResourceKind, String), LockMode> = BTreeMap::new();

    let insert_upgraded =
        |map: &mut BTreeMap<(SchedulerResourceKind, String), LockMode>,
         kind: SchedulerResourceKind,
         id: String,
         mode: LockMode| {
            map.entry((kind, id))
                .and_modify(|existing| *existing = (*existing).max(mode))
                .or_insert(mode);
        };

    for res in base_resources {
        insert_upgraded(&mut merged, res.kind, res.id.clone(), res.mode);
        if res.kind == SchedulerResourceKind::Storage {
            if let Some(st) = cfg.storages.iter().find(|s| s.id == res.id) {
                let io_mode = if res.mode == LockMode::Exclusive
                    || matches!(st.media, MediaType::Hdd | MediaType::Nas | MediaType::Removable)
                {
                    LockMode::Exclusive
                } else {
                    LockMode::Shared
                };
                insert_upgraded(
                    &mut merged,
                    SchedulerResourceKind::IoGroup,
                    st.effective_io_group().to_string(),
                    io_mode,
                );
            }
        }
    }

    merged
        .into_iter()
        .map(|((kind, id), mode)| SchedulerResource { kind, id, mode })
        .collect()
}

/// Returns `true` iff two resource sets conflict on at least one `(kind, id)` where either
/// side requests `Exclusive` access.
pub fn resources_conflict(a: &[SchedulerResource], b: &[SchedulerResource]) -> bool {
    for ra in a {
        for rb in b {
            if ra.kind == rb.kind
                && ra.id == rb.id
                && (ra.mode == LockMode::Exclusive || rb.mode == LockMode::Exclusive)
            {
                return true;
            }
        }
    }
    false
}

/// Evaluate one scheduling tick across currently active, queued, and `Paused(Preempted)` jobs.
///
/// Guarantees:
/// - Dispatches strictly in `(priority DESC, created_at ASC, job_id ASC)` order.
/// - Respects `max_concurrent_jobs` (clamped to `>= 1`).
/// - Prevents lower-priority queued jobs from bypassing a higher-priority waiting job on
///   conflicting resources (priority inversion / starvation guard).
/// - Preempts only non-draining active jobs with strictly lower priority and `preemptible == true`.
/// - Re-queues `Paused(Preempted)` jobs only when they do not conflict with active/dispatched jobs
///   or higher-priority queued jobs waiting to start.
pub fn evaluate_schedule(
    cfg: &SchedulerConfig,
    active: &[ScheduledJobView],
    queued: &[ScheduledJobView],
    paused_preempted: &[ScheduledJobView],
) -> SchedulerDecision {
    let max_concurrent = cfg.max_concurrent_jobs.max(1);
    let mut decision = SchedulerDecision::default();

    let mut sorted_queued: Vec<&ScheduledJobView> = queued.iter().collect();
    sorted_queued.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.job_id.cmp(&b.job_id))
    });

    let active_ids: BTreeSet<&str> = active.iter().map(|j| j.job_id.as_str()).collect();
    let mut simulated_active: Vec<&ScheduledJobView> = active.iter().collect();
    let mut reserved_by_higher_queued: Vec<&ScheduledJobView> = Vec::new();
    let mut preempt_set: BTreeSet<String> = BTreeSet::new();

    for q in sorted_queued {
        let blocked_by_higher = reserved_by_higher_queued
            .iter()
            .any(|h| h.priority > q.priority && resources_conflict(&h.resources, &q.resources));
        if blocked_by_higher {
            continue;
        }

        let conflicts: Vec<&ScheduledJobView> = simulated_active
            .iter()
            .copied()
            .filter(|a| resources_conflict(&a.resources, &q.resources))
            .collect();

        if conflicts.is_empty() {
            if simulated_active.len() < max_concurrent {
                decision.dispatch_job_ids.push(q.job_id.clone());
                simulated_active.push(q);
            } else {
                // At concurrency cap: if a lower-priority preemptible active job exists,
                // preempt the lowest-priority (newest on tie) victim to make room.
                let victim = active
                    .iter()
                    .filter(|a| {
                        !a.is_draining
                            && a.preemptible
                            && a.priority < q.priority
                            && !preempt_set.contains(&a.job_id)
                    })
                    .min_by(|a, b| {
                        a.priority
                            .cmp(&b.priority)
                            .then_with(|| b.created_at.cmp(&a.created_at))
                            .then_with(|| b.job_id.cmp(&a.job_id))
                    });
                if let Some(v) = victim {
                    preempt_set.insert(v.job_id.clone());
                    decision.preempt_job_ids.push(v.job_id.clone());
                }
                reserved_by_higher_queued.push(q);
            }
        } else {
            let can_preempt_all = conflicts.iter().all(|a| {
                active_ids.contains(a.job_id.as_str()) && a.preemptible && a.priority < q.priority
            });
            if can_preempt_all {
                for a in conflicts {
                    if !a.is_draining && preempt_set.insert(a.job_id.clone()) {
                        decision.preempt_job_ids.push(a.job_id.clone());
                    }
                }
            }
            reserved_by_higher_queued.push(q);
        }
    }

    let mut sorted_paused: Vec<&ScheduledJobView> = paused_preempted.iter().collect();
    sorted_paused.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.job_id.cmp(&b.job_id))
    });

    for p in sorted_paused {
        let conflicts_active = simulated_active
            .iter()
            .any(|a| resources_conflict(&p.resources, &a.resources));
        if conflicts_active {
            continue;
        }
        let conflicts_higher_queued = reserved_by_higher_queued
            .iter()
            .any(|h| h.priority > p.priority && resources_conflict(&p.resources, &h.resources));
        if conflicts_higher_queued {
            continue;
        }
        decision.requeue_preempted_job_ids.push(p.job_id.clone());
    }

    decision
}

#[cfg(test)]
mod tests;
